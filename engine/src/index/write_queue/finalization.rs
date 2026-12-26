//! Stub summary for finalization.rs.
use std::sync::Arc;

use crate::types::{TaskInfo, TaskStatus};

use super::{PreparedWriteDocument, PreparedWriteOperation, WriteFinalizationContext};
use crate::index::version_store::ClientTaskRow;

pub(crate) const PERSISTED_VECTORS_DIR: &str = "vectors";

#[cfg(any(test, feature = "fault-injection"))]
static FINALIZATION_FAULTS: once_cell::sync::Lazy<
    dashmap::DashMap<String, std::collections::VecDeque<FinalizationFaultPoint>>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);
#[cfg(test)]
static COMMITS_IN_PROGRESS: once_cell::sync::Lazy<dashmap::DashSet<String>> =
    once_cell::sync::Lazy::new(dashmap::DashSet::new);
#[cfg(any(test, feature = "fault-injection"))]
type BeforeTantivyCommitHook = Arc<dyn Fn(&str) + Send + Sync>;
#[cfg(any(test, feature = "fault-injection"))]
static BEFORE_TANTIVY_COMMIT_HOOKS: once_cell::sync::Lazy<
    dashmap::DashMap<String, BeforeTantivyCommitHook>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);

#[cfg(test)]
struct CommitInProgressGuard<'a> {
    tenant_id: &'a str,
}

#[cfg(test)]
impl Drop for CommitInProgressGuard<'_> {
    fn drop(&mut self) {
        COMMITS_IN_PROGRESS.remove(self.tenant_id);
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) struct BeforeTantivyCommitHookGuard {
    tenant_id: String,
    hook: BeforeTantivyCommitHook,
}

#[cfg(any(test, feature = "fault-injection"))]
impl Drop for BeforeTantivyCommitHookGuard {
    fn drop(&mut self) {
        if let dashmap::mapref::entry::Entry::Occupied(entry) =
            BEFORE_TANTIVY_COMMIT_HOOKS.entry(self.tenant_id.clone())
        {
            if Arc::ptr_eq(entry.get(), &self.hook) {
                entry.remove();
            }
        }
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn set_before_tantivy_commit_hook_for_test(
    tenant_id: &str,
    hook: BeforeTantivyCommitHook,
) -> BeforeTantivyCommitHookGuard {
    match BEFORE_TANTIVY_COMMIT_HOOKS.entry(tenant_id.to_string()) {
        dashmap::mapref::entry::Entry::Vacant(entry) => {
            entry.insert(Arc::clone(&hook));
        }
        dashmap::mapref::entry::Entry::Occupied(_) => {
            panic!("a pre-Tantivy-commit hook is already registered for tenant {tenant_id}")
        }
    }
    BeforeTantivyCommitHookGuard {
        tenant_id: tenant_id.to_string(),
        hook,
    }
}

#[cfg(any(test, feature = "fault-injection"))]
fn run_before_tantivy_commit_hook_for_test(tenant_id: &str) {
    let hook = BEFORE_TANTIVY_COMMIT_HOOKS
        .get(tenant_id)
        .map(|hook| Arc::clone(hook.value()));
    if let Some(hook) = hook {
        hook(tenant_id);
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) struct FinalizationFaultGuard {
    tenant_id: String,
}

#[cfg(test)]
impl FinalizationFaultGuard {
    pub(crate) fn was_triggered(&self) -> bool {
        FINALIZATION_FAULTS
            .get(&self.tenant_id)
            .is_none_or(|faults| faults.is_empty())
    }
}

#[cfg(any(test, feature = "fault-injection"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinalizationFaultPoint {
    BeforeTasklessOplogIntentPersistence,
    DuringTasklessOplogAppendAfterPartialWrite,
    BeforeTasklessOplogRowSync,
    AfterTasklessOplogRowSyncBeforeCompletion,
    DuringTasklessOplogRollback,
    BeforeTantivyCommit,
    DuringOplogAppendAfterPartialDurableWrite,
    AfterOplogAppendBeforeTantivyCommit,
    AfterTantivyCommitBeforeVersionReceipts,
    AfterFirstVersionReceiptStatement,
    AfterVersionTransactionBeforeCommittedSeq,
    BeforeCommittedSeqPublication,
    AfterCommittedSeqBeforeOplogTruncation,
    AfterOplogTruncationBeforeAdmissionAck,
}

#[cfg(any(test, feature = "fault-injection"))]
impl Drop for FinalizationFaultGuard {
    fn drop(&mut self) {
        FINALIZATION_FAULTS.remove(&self.tenant_id);
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn fail_next_commit_for_test(tenant_id: &str) -> FinalizationFaultGuard {
    fail_next_finalization_for_test(tenant_id, FinalizationFaultPoint::BeforeTantivyCommit)
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn fail_next_finalization_for_test(
    tenant_id: &str,
    fault_point: FinalizationFaultPoint,
) -> FinalizationFaultGuard {
    fail_finalization_sequence_for_test(tenant_id, &[fault_point])
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn fail_finalization_sequence_for_test(
    tenant_id: &str,
    fault_points: &[FinalizationFaultPoint],
) -> FinalizationFaultGuard {
    assert!(!fault_points.is_empty(), "a fault sequence cannot be empty");
    let tenant_id = tenant_id.to_string();
    assert!(
        FINALIZATION_FAULTS
            .insert(tenant_id.clone(), fault_points.iter().copied().collect())
            .is_none(),
        "a finalization failure is already armed for tenant {tenant_id}"
    );
    FinalizationFaultGuard { tenant_id }
}

#[cfg(test)]
pub(crate) fn commit_is_in_progress_for_test(tenant_id: &str) -> bool {
    COMMITS_IN_PROGRESS.contains(tenant_id)
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn inject_finalization_fault(
    tenant_id: &str,
    fault_point: FinalizationFaultPoint,
) -> crate::error::Result<()> {
    let should_inject = FINALIZATION_FAULTS
        .get(tenant_id)
        .and_then(|armed| armed.front().copied())
        == Some(fault_point);
    if !should_inject {
        return Ok(());
    }
    let remove_tenant = if let Some(mut armed) = FINALIZATION_FAULTS.get_mut(tenant_id) {
        armed.pop_front();
        armed.is_empty()
    } else {
        false
    };
    if remove_tenant {
        FINALIZATION_FAULTS.remove(tenant_id);
    }
    match fault_point {
        FinalizationFaultPoint::BeforeTantivyCommit => {
            return Err(crate::error::FlapjackError::Tantivy(
                "injected write-queue commit failure".to_string(),
            ));
        }
        FinalizationFaultPoint::DuringOplogAppendAfterPartialDurableWrite => {
            return Err(crate::error::FlapjackError::Io(
                "injected oplog append I/O failure after partial durable write".to_string(),
            ));
        }
        _ => {}
    }
    Err(crate::error::FlapjackError::Tantivy(format!(
        "injected write-queue finalization failure at {fault_point:?}"
    )))
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn finalization_fault_is_armed(
    tenant_id: &str,
    fault_point: FinalizationFaultPoint,
) -> bool {
    FINALIZATION_FAULTS
        .get(tenant_id)
        .and_then(|armed| armed.front().copied())
        == Some(fault_point)
}

pub(super) fn write_valid_documents(
    writer: &mut crate::index::ManagedIndexWriter,
    valid_docs: &[PreparedWriteDocument],
) -> crate::error::Result<Vec<(String, serde_json::Value)>> {
    let mut valid_docs_json = Vec::new();
    for (doc_id, doc_json, tantivy_doc) in valid_docs {
        let phase_start = std::time::Instant::now();
        writer.add_document(tantivy_doc.clone())?;
        super::observe_write_queue_phase(super::PHASE_ADD_STAGING, phase_start);
        valid_docs_json.push((doc_id.clone(), doc_json.clone()));
    }
    Ok(valid_docs_json)
}

/// Append upsert and delete operations to the oplog as a single batch. No-ops
/// if the oplog is `None` or if the batch is empty.
pub(super) fn append_batch_to_oplog(
    oplog: Option<&Arc<crate::index::oplog::OpLog>>,
    task_id: &str,
    batch_ops: &[crate::index::oplog::OpLogOperation],
    tenant_id: &str,
) -> crate::error::Result<Vec<crate::index::oplog::OpLogReceipt>> {
    let Some(oplog) = oplog else {
        return Ok(Vec::new());
    };

    if batch_ops.is_empty() {
        return Ok(Vec::new());
    }

    let phase_start = std::time::Instant::now();
    let result = oplog
        .append_operations_for_task(task_id, batch_ops.to_vec())
        .map_err(|error| {
            tracing::error!("[WQ {}] oplog append failed: {}", tenant_id, error);
            error
        });
    super::observe_write_queue_phase(super::PHASE_OPLOG_APPEND, phase_start);
    result
}

/// Commit the Tantivy writer, catching panics via `catch_unwind` to prevent
/// process abort. Returns commit wall-time in seconds on success; wraps
/// panics and errors into `FlapjackError`.
pub(super) fn commit_writer_with_panic_guard(
    writer: &mut crate::index::ManagedIndexWriter,
    tenant_id: &str,
    added_count: usize,
    deleted_count: usize,
    rejected_count: usize,
) -> crate::error::Result<u64> {
    let phase_start = std::time::Instant::now();
    let _timing = super::timing::CommitTimer(phase_start);
    tracing::info!(
        "[WQ {}] committing {} adds, {} deletes, {} rejected",
        tenant_id,
        added_count,
        deleted_count,
        rejected_count
    );
    #[cfg(any(test, feature = "fault-injection"))]
    run_before_tantivy_commit_hook_for_test(tenant_id);
    #[cfg(any(test, feature = "fault-injection"))]
    inject_finalization_fault(tenant_id, FinalizationFaultPoint::BeforeTantivyCommit)?;
    #[cfg(test)]
    let _commit_in_progress = {
        COMMITS_IN_PROGRESS.insert(tenant_id.to_string());
        CommitInProgressGuard { tenant_id }
    };
    let commit_start = std::time::Instant::now();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| writer.commit())) {
        Ok(Ok(_opstamp)) => {
            super::observe_write_queue_phase(super::PHASE_WRITER_COMMIT, commit_start);
            super::observe_write_queue_commit_succeeded(tenant_id);
            super::observe_write_queue_phase(
                super::PHASE_COMMIT_WRITER_WITH_PANIC_GUARD,
                phase_start,
            );
            Ok(commit_start.elapsed().as_secs())
        }
        Ok(Err(error)) => {
            tracing::error!("[WQ {}] commit error: {}", tenant_id, error);
            Err(error.into())
        }
        Err(panic_info) => {
            let msg = if let Some(message) = panic_info.downcast_ref::<String>() {
                message.clone()
            } else if let Some(message) = panic_info.downcast_ref::<&str>() {
                message.to_string()
            } else {
                "unknown panic in tantivy commit".to_string()
            };
            tracing::error!("[WQ {}] PANIC during commit: {}", tenant_id, msg);
            Err(crate::error::FlapjackError::Tantivy(msg))
        }
    }
}

/// Publish all post-Tantivy state for a committed write batch.
///
/// Per-object versions are committed in one SQLite transaction before the
/// oplog watermark advances.
///
/// This is the committed-post-Tantivy path, so an error here cannot retract the
/// batch — its documents are already durable in the index. The caller
/// ([`super::publish_committed_batch`]) leaves already-published HA tasks
/// uncertain and holds their captured generation; ordinary tasks retain their
/// terminal `Failed` outcome. Both exit the writer and retain durable recovery
/// evidence. Only the pre-commit path compensates, via
/// [`super::compensation::compensate_failed_commit_batch`].
///
/// Recovery is then idempotent re-application, not a blanket replay of oplog
/// receipts: [`super::admission::reconcile_records`] re-drives a surviving
/// admission record only when neither the advanced `committed_seq` nor the
/// version store already reports its task as published.
pub(super) fn finalize_committed_batch(
    context: &WriteFinalizationContext<'_>,
    finalization_permit: Option<&crate::index::oplog::OpLogFinalizationPermit>,
    prepared_ops: &[PreparedWriteOperation],
    build_secs: u64,
    search_already_published: bool,
) -> crate::error::Result<()> {
    let phase_start = std::time::Instant::now();
    if !search_already_published {
        persist_committed_native(context, prepared_ops, build_secs)?;
    }
    let version_start = std::time::Instant::now();
    let committed_watermark = apply_version_receipts(context, prepared_ops)?;
    super::observe_write_queue_phase(super::PHASE_VERSION_STORE_UPDATE, version_start);
    let oplog_state_start = std::time::Instant::now();
    persist_oplog_commit_state(
        context.oplog,
        finalization_permit,
        context.tenant_id,
        committed_watermark,
        prepared_ops,
    )?;
    super::observe_write_queue_phase(
        super::PHASE_OPLOG_COMMIT_STATE_PERSISTENCE,
        oplog_state_start,
    );
    if !search_already_published {
        refresh_committed_search(context, prepared_ops)?;
    }
    #[cfg(feature = "s3-snapshots")]
    if let Some(ha) = context.oplog.and_then(|log| log.ha_index_context()) {
        if let Some(through) = committed_watermark {
            ha.publish_applied(through);
        }
    }
    super::observe_write_queue_phase(super::PHASE_FINALIZE_COMMITTED_BATCH, phase_start);
    Ok(())
}

/// HA keeps record/vector persistence and reader publication under its record
/// guard, then releases readers before the existing history transaction/trim.
#[cfg(all(feature = "s3-snapshots", feature = "vector-search"))]
pub(super) fn publish_ha_search_state(
    context: &WriteFinalizationContext<'_>,
    prepared_ops: &[PreparedWriteOperation],
    build_secs: u64,
) -> crate::error::Result<()> {
    persist_committed_native(context, prepared_ops, build_secs)?;
    refresh_committed_search(context, prepared_ops)
}

fn persist_committed_native(
    context: &WriteFinalizationContext<'_>,
    prepared_ops: &[PreparedWriteOperation],
    build_secs: u64,
) -> crate::error::Result<()> {
    let metadata_start = std::time::Instant::now();
    persist_index_metadata(context.base_path, context.tenant_id, build_secs);
    super::observe_write_queue_phase(super::PHASE_METADATA_PERSISTENCE, metadata_start);
    #[cfg(feature = "vector-search")]
    {
        save_vector_index(context, prepared_ops)?;
    }
    #[cfg(not(feature = "vector-search"))]
    let _ = prepared_ops;
    Ok(())
}

fn refresh_committed_search(
    context: &WriteFinalizationContext<'_>,
    prepared_ops: &[PreparedWriteOperation],
) -> crate::error::Result<()> {
    let reload_start = std::time::Instant::now();
    let written = prepared_ops
        .iter()
        .map(|prepared| prepared.valid_docs.len())
        .sum::<usize>();
    refresh_search_state(
        context.index,
        context.facet_cache,
        context.tenant_id,
        written,
    )?;
    super::observe_write_queue_phase(super::PHASE_READER_RELOAD, reload_start);
    record_segment_health(context.tenant_id, context.index);
    Ok(())
}

pub(super) fn persist_index_metadata(
    base_path: &std::path::Path,
    tenant_id: &str,
    build_secs: u64,
) {
    let tenant_dir = base_path.join(tenant_id);
    if let Ok(mut meta) = crate::index::index_metadata::IndexMetadata::load_or_create(&tenant_dir) {
        meta.last_build_time_s = build_secs;
        if let Err(error) = meta.save(&tenant_dir) {
            tracing::warn!(
                "[WQ {}] failed to save index metadata: {}",
                tenant_id,
                error
            );
        }
    }
}

fn refresh_search_state(
    index: &Arc<crate::index::Index>,
    facet_cache: &super::super::FacetCacheMap,
    tenant_id: &str,
    written: usize,
) -> crate::error::Result<()> {
    let unbuilt = index.reload()?;
    facet_cache.retain(|cache_key, _| !cache_key.belongs_to_tenant(tenant_id));
    // On the writer thread, only the commit's own segment (no larger than
    // what it wrote); a merged segment this reload reveals, or segments a
    // cold open's or settings change's build holds, go to a background build
    // so the commit's task never waits for them.
    unbuilt.build_own(u32::try_from(written).unwrap_or(u32::MAX));
    Ok(())
}

/// Persist the in-memory VectorIndex to disk and save the embedder fingerprint
/// for change detection. Skips entirely when no vectors were modified in the batch.
#[cfg(feature = "vector-search")]
fn save_vector_index(
    context: &WriteFinalizationContext<'_>,
    prepared_ops: &[PreparedWriteOperation],
) -> crate::error::Result<()> {
    if !prepared_ops
        .iter()
        .any(|prepared| prepared.vectors_modified)
    {
        return Ok(());
    }
    #[cfg(feature = "s3-snapshots")]
    let strict = context
        .oplog
        .is_some_and(|oplog| oplog.ha_append_checks_enabled());
    #[cfg(not(feature = "s3-snapshots"))]
    let strict = false;
    let vectors_dir = context
        .base_path
        .join(context.tenant_id)
        .join(PERSISTED_VECTORS_DIR);
    let started = std::time::Instant::now();
    let result: crate::error::Result<()> = (|| {
        let index = context
            .vector_ctx
            .vector_indices
            .get(context.tenant_id)
            .ok_or_else(|| crate::FlapjackError::Io("modified vector index is missing".into()))?;
        let guard = index.read().map_err(|_| {
            crate::FlapjackError::Io("modified vector index lock is poisoned".into())
        })?;
        guard
            .save(&vectors_dir)
            .map_err(|e| crate::FlapjackError::Tantivy(e.to_string()))?;
        if strict {
            std::fs::File::open(vectors_dir.join("index.usearch"))?.sync_all()?;
        }
        if !context.embedder_configs.is_empty() {
            crate::vector::config::EmbedderFingerprint::from_configs(
                context.embedder_configs,
                guard.dimensions(),
            )
            .save(&vectors_dir)?;
        }
        if strict {
            crate::index::utils::sync_directory(&vectors_dir)?;
            crate::index::utils::sync_directory(&context.base_path.join(context.tenant_id))?;
        }
        Ok(())
    })();
    super::observe_write_queue_phase(super::PHASE_VECTOR_SAVE, started);
    if let Err(error) = result {
        if strict {
            return Err(crate::FlapjackError::IndexPaused(format!(
                "HA vector persistence failed: {error}"
            )));
        }
        tracing::error!(tenant_id = context.tenant_id, %error, "failed to save vector index or fingerprint");
    }
    Ok(())
}

pub(super) fn ha_vector_save_failure(error: &crate::FlapjackError) -> bool {
    matches!(error, crate::FlapjackError::IndexPaused(message) if message.starts_with("HA vector persistence failed:"))
}

fn apply_version_receipts(
    context: &WriteFinalizationContext<'_>,
    prepared_ops: &[PreparedWriteOperation],
) -> crate::error::Result<Option<u64>> {
    let base_path = context.base_path;
    let tenant_id = context.tenant_id;
    let receipts: Vec<_> = prepared_ops
        .iter()
        .flat_map(|prepared| prepared.oplog_receipts.iter().cloned())
        .collect();
    #[cfg(feature = "s3-snapshots")]
    let ha = context.oplog.and_then(|log| log.ha_index_context());
    #[cfg(feature = "s3-snapshots")]
    let ha_tasks = if ha.is_some() {
        if prepared_ops
            .iter()
            .any(|op| op.oplog_ops.len() != op.oplog_receipts.len())
        {
            return Err(crate::FlapjackError::Io(
                "HA task frame/receipt count differs".into(),
            ));
        }
        Some(crate::index::ha_log::task_numbers::applied_client_rows(
            context.oplog.map(AsRef::as_ref),
            prepared_ops.iter().flat_map(|op| {
                op.oplog_receipts
                    .iter()
                    .zip(&op.oplog_ops)
                    .map(|(receipt, operation)| (receipt.seq, &operation.payload))
            }),
        )?)
    } else {
        None
    };
    #[cfg(not(feature = "s3-snapshots"))]
    let ha_tasks: Option<Vec<ClientTaskRow>> = None;
    let client_tasks = if let Some(tasks) = ha_tasks {
        tasks
    } else if context.client_task_rows {
        client_task_rows(prepared_ops)
    } else {
        Vec::new()
    };
    let committed_watermark = receipts.last().map(|receipt| receipt.seq);
    if committed_watermark.is_none() && client_tasks.is_empty() {
        return Ok(None);
    }
    // A batch without receipts (nothing matched) still finished its tasks:
    // it runs the transaction for their rows alone, with no admission evidence.
    let finalized_task_ids: Vec<_> = if committed_watermark.is_some() {
        prepared_ops
            .iter()
            .map(|prepared| prepared.task_id.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let tenant_path = base_path.join(tenant_id);
    let version_store = crate::index::version_store::VersionStore::open(&tenant_path)?;
    version_store.apply_receipts_and_tasks_with_hook(
        &receipts,
        &finalized_task_ids,
        &client_tasks,
        Some(client_task_bound(tenant_id)),
        |_applied_statement_count| {
            #[cfg(any(test, feature = "fault-injection"))]
            if _applied_statement_count == 1 {
                inject_finalization_fault(
                    tenant_id,
                    FinalizationFaultPoint::AfterFirstVersionReceiptStatement,
                )
                .map_err(|error| {
                    crate::index::version_store::VersionStoreError::Injected(error.to_string())
                })?;
            }
            Ok(())
        },
    )?;
    #[cfg(any(test, feature = "fault-injection"))]
    inject_finalization_fault(
        tenant_id,
        FinalizationFaultPoint::AfterVersionTransactionBeforeCommittedSeq,
    )?;
    Ok(committed_watermark)
}

/// One row per finished record-write task: its client number and its last
/// oplog row. The caller skips this for an HA engine (task read design rule 3).
fn client_task_rows(prepared_ops: &[PreparedWriteOperation]) -> Vec<ClientTaskRow> {
    prepared_ops
        .iter()
        .filter_map(|prepared| {
            Some(ClientTaskRow {
                number: prepared.numeric_id.parse().ok()?,
                last_seq: prepared
                    .oplog_receipts
                    .last()
                    .map_or(0, |receipt| receipt.seq),
            })
        })
        .collect()
}

/// Lowered client task bounds per index name, for tests that need a trim
/// within a few writes. Process-wide, like the armed faults above.
#[cfg(any(test, feature = "fault-injection"))]
static CLIENT_TASK_BOUNDS: once_cell::sync::Lazy<
    dashmap::DashMap<String, crate::index::version_store::ClientTaskBound>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) struct ClientTaskBoundGuard {
    tenant_id: String,
}

#[cfg(any(test, feature = "fault-injection"))]
impl Drop for ClientTaskBoundGuard {
    fn drop(&mut self) {
        CLIENT_TASK_BOUNDS.remove(&self.tenant_id);
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn set_client_task_bound_for_test(
    tenant_id: &str,
    keep: usize,
    every: usize,
) -> ClientTaskBoundGuard {
    CLIENT_TASK_BOUNDS.insert(
        tenant_id.to_string(),
        crate::index::version_store::ClientTaskBound { keep, every },
    );
    ClientTaskBoundGuard {
        tenant_id: tenant_id.to_string(),
    }
}

fn client_task_bound(_tenant_id: &str) -> crate::index::version_store::ClientTaskBound {
    #[cfg(any(test, feature = "fault-injection"))]
    if let Some(bound) = CLIENT_TASK_BOUNDS.get(_tenant_id) {
        return *bound;
    }
    Default::default()
}

pub(super) fn forget_finalized_tasks(
    base_path: &std::path::Path,
    tenant_id: &str,
    prepared_ops: &[PreparedWriteOperation],
) {
    let task_ids: Vec<_> = prepared_ops
        .iter()
        .map(|prepared| prepared.task_id.as_str())
        .collect();
    let tenant_path = base_path.join(tenant_id);
    let result = crate::index::version_store::VersionStore::open(&tenant_path)
        .and_then(|store| store.remove_finalized_tasks(&task_ids));
    if let Err(error) = result {
        tracing::warn!("[WQ {tenant_id}] failed to prune finalized admission evidence: {error}");
    }
}

fn oplog_retention() -> u64 {
    std::env::var("FLAPJACK_OPLOG_RETENTION")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1000)
}

fn truncate_committed_oplog(
    oplog: &crate::index::oplog::OpLog,
    committed_seq: u64,
) -> crate::error::Result<()> {
    // HA computes a ceiling from the verified snapshot and uploaded source
    // sequence. The commit boundary supplies the last independent safety bound.
    if std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1") {
        #[cfg(feature = "s3-snapshots")]
        {
            let through = committed_seq.min(oplog.ha_trim_limit());
            if through > 0 {
                oplog.truncate_before(through.saturating_add(1))?;
            }
        }
        return Ok(());
    }
    let retention = oplog_retention();
    if committed_seq >= retention {
        let before_seq = committed_seq.saturating_sub(retention).saturating_add(1);
        oplog.truncate_before(before_seq)?;
    }
    Ok(())
}

/// Write the committed sequence number to disk and truncate oplog entries older
/// than the retention window (`FLAPJACK_OPLOG_RETENTION`, default 1000 entries).
fn persist_oplog_commit_state(
    oplog: Option<&Arc<crate::index::oplog::OpLog>>,
    finalization_permit: Option<&crate::index::oplog::OpLogFinalizationPermit>,
    tenant_id: &str,
    committed_watermark: Option<u64>,
    prepared_ops: &[PreparedWriteOperation],
) -> crate::error::Result<()> {
    let Some(committed_seq) = committed_watermark else {
        return Ok(());
    };
    let oplog = oplog.ok_or_else(|| {
        crate::error::FlapjackError::Io(format!(
            "committed receipts for tenant {tenant_id} have no oplog owner"
        ))
    })?;
    let permit = finalization_permit.ok_or_else(|| {
        crate::error::FlapjackError::Io(format!(
            "committed receipts for tenant {tenant_id} have no finalization permit"
        ))
    })?;
    permit.advance_committed_seq(
        committed_seq,
        prepared_ops
            .iter()
            .flat_map(|prepared| prepared.oplog_receipts.iter().map(|receipt| receipt.seq)),
    )?;
    #[cfg(any(test, feature = "fault-injection"))]
    inject_finalization_fault(
        tenant_id,
        FinalizationFaultPoint::AfterCommittedSeqBeforeOplogTruncation,
    )?;
    #[cfg(any(test, feature = "fault-injection"))]
    if FINALIZATION_FAULTS.get(tenant_id).is_some_and(|armed| {
        armed.front().copied()
            == Some(FinalizationFaultPoint::AfterOplogTruncationBeforeAdmissionAck)
    }) {
        oplog.rotate_segment_for_test()?;
    }
    truncate_committed_oplog(oplog, committed_seq)?;
    #[cfg(any(test, feature = "fault-injection"))]
    inject_finalization_fault(
        tenant_id,
        FinalizationFaultPoint::AfterOplogTruncationBeforeAdmissionAck,
    )?;
    Ok(())
}

/// Update the task status to `Succeeded` with indexed and rejected document
/// counts. Writes to both the string task ID and numeric ID entries.
pub(super) fn mark_task_succeeded(
    tasks: &Arc<dashmap::DashMap<String, TaskInfo>>,
    prepared: &PreparedWriteOperation,
    log_tail: Option<u64>,
) -> Option<super::timing::Completed> {
    // Runs on this thread before either status flips, so every reader that
    // sees the task succeeded is ordered after what the hook observed.
    #[cfg(test)]
    if let Some(hook) = TASK_SUCCEEDED_HOOKS
        .get(&prepared.task_id)
        .map(|hook| Arc::clone(&hook))
    {
        hook();
    }
    let (total_rejected, rejected_documents) = prepared.finalized_rejections();
    let sequences = (std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1")).then(|| {
        prepared
            .oplog_receipts
            .iter()
            .map(|receipt| receipt.seq)
            .collect::<std::sync::Arc<[u64]>>()
    });
    // Public no-effect writes own one canonical marker. Keep the ordinary
    // no-row tail fallback, and preserve ignored-patch counts below.
    let noop_seq =
        if prepared.oplog_ops.len() == 1 && prepared.oplog_ops[0].op_type == "task_complete" {
            sequences.as_ref().and_then(|rows| rows.last().copied())
        } else {
            sequences
                .as_ref()
                .filter(|rows| rows.is_empty())
                .and(log_tail)
        };
    let mut timing = None;
    let mut ids = vec![&prepared.task_id];
    if prepared.numeric_id != prepared.task_id {
        ids.push(&prepared.numeric_id);
    }
    for id in ids {
        tasks.alter(id, |_, mut task| {
            // The string-id entry carries the timing; the numeric copy drops it.
            if id == &prepared.task_id {
                timing = task.write_timing.take();
            } else {
                task.write_timing = None;
            }
            task.committed_oplog_seqs = sequences.clone();
            task.status = TaskStatus::Succeeded;
            #[cfg(feature = "s3-snapshots")]
            {
                task.ha_retry = None;
            }
            task.indexed_documents = prepared.indexed_document_count();
            task.rejected_documents = rejected_documents.clone();
            task.rejected_count = total_rejected;
            // The HA count check matches rows; some actions write none.
            task.received_documents = task
                .received_documents
                .saturating_sub(prepared.unwritten_actions);
            if noop_seq.is_some() {
                task.ha_noop_source_seq = noop_seq;
            }
            task
        });
    }
    super::timing::finish(timing, "succeeded")
}

/// Runs just before a task reads succeeded: what any reader of the success
/// can rely on being committed.
#[cfg(test)]
pub(crate) static TASK_SUCCEEDED_HOOKS: once_cell::sync::Lazy<
    dashmap::DashMap<String, Arc<dyn Fn() + Send + Sync>>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);

pub(super) fn mark_compact_task_succeeded(
    tasks: &Arc<dashmap::DashMap<String, TaskInfo>>,
    task_id: &str,
) {
    let numeric_id = numeric_task_id(tasks, task_id);
    tasks.alter(task_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
    tasks.alter(&numeric_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
}

fn numeric_task_id(tasks: &Arc<dashmap::DashMap<String, TaskInfo>>, task_id: &str) -> String {
    tasks
        .get(task_id)
        .map(|task| task.numeric_id.to_string())
        .unwrap_or_else(|| task_id.to_string())
}

/// TODO: Document apply_failed_status.
fn apply_failed_status(
    tasks: &Arc<dashmap::DashMap<String, TaskInfo>>,
    task_id: &str,
    numeric_id: &str,
    message: &str,
) -> Option<super::timing::Completed> {
    let mut timing = None;
    tasks.alter(task_id, |_, mut task| {
        timing = task.write_timing.take();
        task.status = TaskStatus::Failed(message.to_string());
        #[cfg(feature = "s3-snapshots")]
        {
            task.ha_retry = None;
        }
        task.indexed_documents = 0;
        task.rejected_documents.clear();
        task.rejected_count = 0;
        task
    });
    tasks.alter(numeric_id, |_, mut task| {
        task.write_timing = None;
        task.status = TaskStatus::Failed(message.to_string());
        #[cfg(feature = "s3-snapshots")]
        {
            task.ha_retry = None;
        }
        task.indexed_documents = 0;
        task.rejected_documents.clear();
        task.rejected_count = 0;
        task
    });
    super::timing::finish(timing, "failed")
}

/// Mark every task in a failed batch as failed before the write worker exits.
///
/// Batched write-queue errors are terminal for the worker task. Updating each
/// queued task here prevents them from getting stranded in queued/processing
/// states when a shared batch dependency (settings load, commit, reload, etc.)
/// aborts the whole flush.
pub(super) fn mark_tasks_failed(
    tasks: &Arc<dashmap::DashMap<String, TaskInfo>>,
    task_ids: &[String],
    error: &crate::error::FlapjackError,
) {
    let message = error.to_string();
    let logs: Vec<_> = task_ids
        .iter()
        .filter_map(|task_id| {
            let numeric_id = numeric_task_id(tasks, task_id);
            apply_failed_status(tasks, task_id, &numeric_id, &message)
        })
        .collect();
    drop(logs);
}

/// Force-merge all segments into one and garbage-collect stale files.
pub(super) fn compact_segments(
    index: &Arc<crate::index::Index>,
    tasks: &Arc<dashmap::DashMap<String, TaskInfo>>,
    task_id: &str,
    writer: &mut crate::index::ManagedIndexWriter,
    tenant_id: &str,
) -> crate::error::Result<()> {
    tasks.alter(task_id, |_, mut t| {
        t.status = TaskStatus::Processing;
        t
    });

    // A background merge still running over segments this compaction would
    // merge again makes whichever of the two ends second fail ("segments that
    // were merged could not be found"), and that error would stop the
    // index's write worker. Wait for running merges first: this worker is the
    // writer's only committer, so none starts again before the merge below.
    while writer.is_merging() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Every error below marks the task failed: the worker carries on after a
    // failed compaction, so an unmarked task would read Processing for ever.
    let result: crate::error::Result<()> = (|| {
        let segment_ids = index.inner().searchable_segment_ids()?;
        tracing::info!(
            "[WQ {}] compacting {} segments",
            tenant_id,
            segment_ids.len()
        );
        if segment_ids.len() > 1 {
            let merge_future = writer.merge(&segment_ids);
            // Block on the merge (runs in Tantivy's merge thread pool).
            // wait() returns Option<SegmentMeta>; None means all docs were deleted.
            if let Err(e) = merge_future.wait() {
                tracing::error!("[WQ {}] merge failed: {}", tenant_id, e);
                return Err(crate::error::FlapjackError::Tantivy(e.to_string()));
            }
        }

        // Clean up orphaned segment files left by completed merges
        let gc_result = writer
            .garbage_collect_files()
            .wait()
            .map_err(|e| crate::error::FlapjackError::Tantivy(e.to_string()))?;
        tracing::info!(
            "[WQ {}] compact done, gc removed {} files",
            tenant_id,
            gc_result.deleted_files.len()
        );
        super::observe_write_queue_gc_removed_files(
            tenant_id,
            gc_result.deleted_files.len() as u64,
        );

        let unbuilt = index.reload()?;
        // The merged segment is built off the writer thread: the queue's next
        // writes must not wait for a whole-index build.
        unbuilt.build_own(0);
        if let Some(observation) = record_segment_health(tenant_id, index) {
            super::observe_write_queue_settled_index_bytes(tenant_id, &observation);
        }
        Ok(())
    })();

    if let Err(error) = &result {
        mark_tasks_failed(tasks, &[task_id.to_string()], error);
    }

    result
}

pub(super) fn record_segment_health(
    tenant_id: &str,
    index: &Arc<crate::index::Index>,
) -> Option<super::segment_observation::SegmentObservation> {
    match super::segment_observation::observe_segments(index) {
        Ok(observation) => {
            super::observe_write_queue_segment_health(tenant_id, &observation);
            Some(observation)
        }
        Err(error) => {
            tracing::warn!(
                "[WQ {}] failed to observe segment health: {}",
                tenant_id,
                error
            );
            None
        }
    }
}

/// Get or create a VectorIndex for a tenant. Uses actual vector length for dimensions.
/// If the entry already exists in the DashMap, returns it. Otherwise creates a new one.
#[cfg(feature = "vector-search")]
pub(super) fn get_or_create_vector_index(
    vector_indices: &dashmap::DashMap<
        String,
        Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>,
    >,
    tenant_id: &str,
    dimensions: usize,
) -> (
    Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>,
    bool,
) {
    use dashmap::mapref::entry::Entry;
    match vector_indices.entry(tenant_id.to_owned()) {
        Entry::Occupied(entry) => (Arc::clone(entry.get()), false),
        Entry::Vacant(entry) => {
            let vi =
                crate::vector::index::VectorIndex::new(dimensions, usearch::ffi::MetricKind::Cos)
                    .expect("failed to create VectorIndex");
            let arc = Arc::new(std::sync::RwLock::new(vi));
            entry.insert(Arc::clone(&arc));
            (arc, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial(write_queue_commit_failure_hook)]
    fn commit_failure_hooks_are_isolated_by_tenant() {
        let _tenant_a_hook = fail_next_commit_for_test("fault_hook_tenant_a");
        let _tenant_b_hook = fail_next_commit_for_test("fault_hook_tenant_b");

        assert!(
            inject_finalization_fault(
                "fault_hook_tenant_a",
                FinalizationFaultPoint::BeforeTantivyCommit,
            )
            .is_err(),
            "arming tenant B must not overwrite tenant A's pending failure"
        );
        assert!(
            inject_finalization_fault(
                "fault_hook_tenant_b",
                FinalizationFaultPoint::BeforeTantivyCommit,
            )
            .is_err(),
            "each tenant must retain its own one-shot failure"
        );
        assert!(
            inject_finalization_fault(
                "fault_hook_tenant_a",
                FinalizationFaultPoint::BeforeTantivyCommit,
            )
            .is_ok(),
            "tenant-scoped failures must be consumed exactly once"
        );
    }

    #[test]
    #[serial_test::serial(write_queue_commit_failure_hook)]
    fn before_tantivy_commit_hooks_are_isolated_and_removed_by_their_guard() {
        let tenant_a_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tenant_b_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tenant_a_guard = set_before_tantivy_commit_hook_for_test("hook_tenant_a", {
            let calls = Arc::clone(&tenant_a_calls);
            Arc::new(move |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        });
        let _tenant_b_guard = set_before_tantivy_commit_hook_for_test("hook_tenant_b", {
            let calls = Arc::clone(&tenant_b_calls);
            Arc::new(move |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        });

        run_before_tantivy_commit_hook_for_test("hook_tenant_a");
        run_before_tantivy_commit_hook_for_test("hook_tenant_b");
        drop(tenant_a_guard);
        run_before_tantivy_commit_hook_for_test("hook_tenant_a");
        run_before_tantivy_commit_hook_for_test("hook_tenant_b");

        assert_eq!(tenant_a_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tenant_b_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn replication_origin_proof_finalization_precedes_committed_seq() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let tenant_id = "durable_finalization";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
        let oplog = Arc::new(
            crate::index::oplog::OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node")
                .unwrap(),
        );
        let mut finalization_permit = oplog.acquire_finalization().await.unwrap();
        let receipts = oplog
            .append_operations_for_task(
                "task-1",
                vec![
                    crate::index::oplog::OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({"objectID": "doc-a", "body": {"objectID": "doc-a"}}),
                        crate::index::oplog::OpLogOrigin::new(5000, "node-a").with_origin_seq(50),
                    ),
                    crate::index::oplog::OpLogOperation::replicated(
                        "delete",
                        serde_json::json!({"objectID": "doc-b"}),
                        crate::index::oplog::OpLogOrigin::new(6000, "node-b").with_origin_seq(60),
                    ),
                ],
            )
            .unwrap();
        let mut prepared = PreparedWriteOperation::new("task-1".to_string(), "1".to_string());
        prepared.oplog_receipts = receipts;
        let tasks = Arc::new(dashmap::DashMap::new());
        let admission_store = Arc::new(
            super::super::admission::WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap(),
        );
        let facet_cache = Arc::new(crate::index::FacetCache::default());
        #[cfg(feature = "vector-search")]
        let vector_ctx = super::super::VectorWriteContext::new(Arc::new(dashmap::DashMap::new()));
        let context = WriteFinalizationContext {
            #[cfg(feature = "vector-search")]
            vector_undo: super::super::vector_undo::VectorUndo::default(),
            tenant_id,
            index: &index,
            tasks: &tasks,
            client_task_rows: true,
            base_path: temp_dir.path(),
            oplog: Some(&oplog),
            admission_store: &admission_store,
            facet_cache: &facet_cache,
            #[cfg(feature = "vector-search")]
            vector_ctx: &vector_ctx,
            #[cfg(feature = "vector-search")]
            embedder_configs: &[],
        };

        finalize_committed_batch(&context, Some(&finalization_permit), &[prepared], 0, false)
            .unwrap();
        finalization_permit.mark_safe();

        let version_store = crate::index::version_store::VersionStore::open(&tenant_path).unwrap();
        assert_eq!(
            version_store.get("doc-a").unwrap(),
            Some(
                crate::index::version_store::VersionRecord::new(5000, "node-a", false, 1,)
                    .with_origin_proof(
                        50,
                        crate::index::oplog::upsert_effect_digest(
                            &crate::types::Document::from_json(
                                &serde_json::json!({"objectID": "doc-a"}),
                            )
                            .unwrap(),
                        ),
                    )
            )
        );
        assert_eq!(
            version_store.get("doc-b").unwrap(),
            Some(
                crate::index::version_store::VersionRecord::new(6000, "node-b", true, 2,)
                    .with_origin_proof(60, crate::index::oplog::delete_effect_digest("doc-b"))
            )
        );
        assert_eq!(
            crate::index::oplog::read_committed_seq(&tenant_path),
            2,
            "the durable version transaction must complete before the watermark advances"
        );
        assert_eq!(
            oplog
                .read_since(0)
                .unwrap()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "freshly committed oplog rows must remain retained"
        );
    }
}
