//! Stub summary for batch.rs.
#[cfg(test)]
#[path = "batch_delete_tests.rs"]
mod batch_delete_tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::State;
use axum::Json;

use super::super::indices::clear_index_impl;
use super::super::replicas::sync_add_documents_to_standard_replicas;
use super::super::AppState;
use super::{
    check_record_size_at, delete_documents_durable_task_aware, patch_task_error,
    sync_delete_documents_to_standard_replicas_task_aware, validate_prepared_document,
    AddDocumentsError,
};
use crate::dto::{AddDocumentsRequest, AddDocumentsResponse, BatchOperation};
use crate::pause_registry::check_not_paused;
use flapjack::error::FlapjackError;
use flapjack::index::partial_update::{PartialPatch, RecordPatches};
use flapjack::types::Document;

/// A request's writes folded per record: at most one save or delete, then the
/// record's later patches in request order (merged on the write thread).
#[derive(Default)]
struct PendingBatchOperations {
    documents: HashMap<String, Document>,
    deletes: HashSet<String>,
    patches: HashMap<String, RecordPatches>,
    explicit_delete_count: u64,
    operation_count: u64,
}

struct DrainedBatchOperations {
    documents: Vec<Document>,
    deletes: Vec<String>,
    patches: Vec<RecordPatches>,
    explicit_delete_count: u64,
    operation_count: u64,
}

impl PendingBatchOperations {
    fn is_empty(&self) -> bool {
        self.operation_count == 0
    }

    /// A save replaces the record: earlier patches of it in this request go.
    fn push_document(&mut self, document: Document) {
        self.deletes.remove(&document.id);
        self.patches.remove(&document.id);
        self.documents.insert(document.id.clone(), document);
    }

    fn push_explicit_delete(&mut self, object_id: String) {
        self.documents.remove(&object_id);
        self.patches.remove(&object_id);
        self.deletes.insert(object_id);
        self.explicit_delete_count += 1;
    }

    fn push_patch(&mut self, object_id: String, patch: PartialPatch) {
        self.patches
            .entry(object_id.clone())
            .or_insert_with(|| RecordPatches::new(object_id, Vec::new()))
            .patches
            .push(patch);
    }

    fn record_operation(&mut self) {
        self.operation_count += 1;
    }

    fn drain(&mut self) -> DrainedBatchOperations {
        let drained = DrainedBatchOperations {
            documents: std::mem::take(&mut self.documents).into_values().collect(),
            deletes: std::mem::take(&mut self.deletes).into_iter().collect(),
            patches: std::mem::take(&mut self.patches).into_values().collect(),
            explicit_delete_count: self.explicit_delete_count,
            operation_count: self.operation_count,
        };
        self.explicit_delete_count = 0;
        self.operation_count = 0;
        drained
    }
}

#[derive(Default)]
struct BatchExecutionState {
    object_ids: Vec<String>,
    anonymous_occurrences: HashMap<String, usize>,
    pending: PendingBatchOperations,
    last_task_id: Option<i64>,
}

impl BatchExecutionState {
    fn push_object_id(&mut self, object_id: String) {
        self.object_ids.push(object_id);
    }

    fn queue_delete(
        &mut self,
        action: &str,
        body: HashMap<String, serde_json::Value>,
    ) -> Result<(), FlapjackError> {
        let object_id = required_object_id(&body, action)?;
        self.push_object_id(object_id.clone());
        self.pending.push_explicit_delete(object_id);
        self.pending.record_operation();
        Ok(())
    }

    /// Queue a partial update. The index's write thread merges the record's
    /// patches, in order, onto the newest state of the record, including a
    /// save or delete of it earlier in this request.
    fn queue_partial_update(
        &mut self,
        body: HashMap<String, serde_json::Value>,
        create_if_not_exists: bool,
        position: usize,
    ) -> Result<(), FlapjackError> {
        let object_id = required_object_id(&body, "partialUpdateObject")?;
        self.push_object_id(object_id.clone());
        self.pending.record_operation();
        self.pending.push_patch(
            object_id,
            PartialPatch {
                body: body.into_iter().collect(),
                create_if_not_exists,
                position: Some(position),
            },
        );
        Ok(())
    }

    /// Queues an `addObject` or `updateObject` record.
    fn queue_upsert(
        &mut self,
        state: &Arc<AppState>,
        index_name: &str,
        action: &str,
        body: HashMap<String, serde_json::Value>,
        position: usize,
    ) -> Result<(), FlapjackError> {
        let document = upsert_document(action, body, &mut self.anonymous_occurrences)?;
        self.push_object_id(document.id.clone());
        self.pending.record_operation();
        validate_prepared_document(state, index_name, &document, Some(position))?;
        self.pending.push_document(document);
        Ok(())
    }

    async fn clear(
        &mut self,
        state: &Arc<AppState>,
        index_name: &str,
    ) -> Result<(), AddDocumentsError> {
        self.flush_pending(state, index_name).await?;
        let index_name = index_name.to_string();
        self.last_task_id = Some(clear_index_impl(state, &index_name).await?);
        Ok(())
    }

    /// Applies a single batch write operation (add, update, partial update, or delete).
    async fn apply_operation(
        &mut self,
        state: &Arc<AppState>,
        index_name: &str,
        operation: BatchOperation,
        position: usize,
    ) -> Result<(), AddDocumentsError> {
        let BatchOperation {
            action,
            index_name: _,
            body,
            create_if_not_exists,
        } = operation;
        let body = operation_body(&action, body)?;

        match action.as_str() {
            "deleteObject" => self.queue_delete(&action, body).map_err(Into::into),
            "partialUpdateObject" => self
                .queue_partial_update(body, create_if_not_exists.unwrap_or(true), position)
                .map_err(Into::into),
            "partialUpdateObjectNoCreate" => self
                .queue_partial_update(body, false, position)
                .map_err(Into::into),
            "updateObject" | "addObject" => self
                .queue_upsert(state, index_name, &action, body, position)
                .map_err(Into::into),
            "clear" => self.clear(state, index_name).await,
            _ => Err(Into::into(FlapjackError::InvalidQuery(format!(
                "Unsupported batch action: {}",
                action
            )))),
        }
    }

    async fn flush_pending(
        &mut self,
        state: &Arc<AppState>,
        index_name: &str,
    ) -> Result<(), AddDocumentsError> {
        if let Some(task_id) =
            flush_pending_batch_operations(state, index_name, &mut self.pending).await?
        {
            self.last_task_id = Some(task_id);
        }
        Ok(())
    }

    async fn into_response(
        self,
        state: &Arc<AppState>,
        index_name: &str,
    ) -> Result<AddDocumentsResponse, FlapjackError> {
        let task_id = match self.last_task_id {
            Some(task_id) => task_id,
            None => {
                state
                    .manager
                    .make_noop_task_durable(index_name)
                    .await?
                    .numeric_id
            }
        };

        Ok(AddDocumentsResponse::Algolia {
            task_id,
            object_ids: self.object_ids,
        })
    }
}

fn batch_operations_from_request(req: AddDocumentsRequest) -> Vec<BatchOperation> {
    match req {
        AddDocumentsRequest::Batch { requests } => requests,
        AddDocumentsRequest::Legacy { documents: docs } => docs
            .into_iter()
            .map(|body| BatchOperation {
                action: "addObject".to_string(),
                index_name: None,
                body: Some(body),
                create_if_not_exists: None,
            })
            .collect(),
    }
}

fn validate_batch_size(operation_count: usize) -> Result<(), FlapjackError> {
    let max_batch_size: usize = std::env::var("FLAPJACK_MAX_BATCH_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000);
    if operation_count > max_batch_size {
        return Err(FlapjackError::BatchTooLarge {
            size: operation_count,
            max: max_batch_size,
        });
    }
    Ok(())
}

pub(super) fn operation_body(
    action: &str,
    body: Option<HashMap<String, serde_json::Value>>,
) -> Result<HashMap<String, serde_json::Value>, FlapjackError> {
    match (action, body) {
        ("clear", maybe_body) => Ok(maybe_body.unwrap_or_default()),
        (_, Some(body)) => Ok(body),
        _ => Err(FlapjackError::InvalidQuery(format!(
            "Missing body in {}",
            action
        ))),
    }
}

/// Refuse a bad record before anything is written: a multi-index batch then
/// commits index by index, so a refusal found later would leave earlier
/// indexes written. Checks each record action's body, objectID and size.
fn validate_operations(operations: &[(usize, BatchOperation)]) -> Result<(), FlapjackError> {
    for (position, operation) in operations {
        let action = operation.action.as_str();
        // Algolia's `delete` deletes the index, not the objectID in its body.
        // Refuse it before any group can write, rather than route a catalog
        // operation through the record queue or the HA document pipeline.
        if action == "delete" {
            return Err(FlapjackError::InvalidQuery(
                "Batch action 'delete' deletes an index and is not supported; use DELETE /1/indexes/{indexName}".into(),
            ));
        }
        let names_record = matches!(
            action,
            "updateObject" | "partialUpdateObject" | "partialUpdateObjectNoCreate" | "deleteObject"
        );
        let body = match &operation.body {
            Some(body) if action != "clear" => body,
            None if names_record || action == "addObject" => {
                return Err(FlapjackError::InvalidQuery(format!(
                    "Missing body in {action}"
                )))
            }
            _ => continue,
        };
        let object_id = if names_record {
            Some(required_object_id(body, action)?)
        } else {
            Document::object_id_value(body.get("objectID"))?.map(std::borrow::Cow::into_owned)
        };
        if !matches!(action, "deleteObject") {
            check_record_size_at(body, Some(*position), object_id.as_deref())?;
            if body.contains_key("_geoloc") {
                let id = || object_id.unwrap_or_else(|| super::auto_id_from_body(body.iter()));
                if action.starts_with("partialUpdate") {
                    super::validate_geo_patch(id, body.get("_geoloc"))?;
                } else {
                    super::validate_geo_body(id, body.get("_geoloc"))?;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn required_object_id(
    body: &HashMap<String, serde_json::Value>,
    action: &str,
) -> Result<String, FlapjackError> {
    Document::object_id_value(body.get("objectID"))?
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| FlapjackError::InvalidQuery(format!("Missing objectID in {}", action)))
}

/// Commit accumulated document adds and deletes for a single index, replicate the resulting oplog entries, update usage counters, and reset the pending buffers.
///
/// # Returns
///
/// The task ID of the committed work, or `None` if both buffers were empty.
async fn flush_pending_batch_operations(
    state: &Arc<AppState>,
    index_name: &str,
    pending: &mut PendingBatchOperations,
) -> Result<Option<i64>, AddDocumentsError> {
    if pending.is_empty() {
        return Ok(None);
    }

    let DrainedBatchOperations {
        documents,
        deletes,
        patches,
        explicit_delete_count,
        operation_count,
    } = pending.drain();

    // Capture oplog seq before write so we can replicate only the new ops.
    let pre_seq = state
        .manager
        .get_oplog(index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);

    // Final saves and deletes have disjoint IDs, so grouped admission preserves
    // each ID's folded effect. Counts still describe the original operations.
    let task_id = if !patches.is_empty() {
        // One operation for the whole flush, so a merged record the write
        // thread refuses applies nothing from this request.
        let merged: Vec<_> = patches.iter().map(|record| record.merged.clone()).collect();
        // A save followed by a patch of the same record writes the merged
        // record: the replicas get that, not the save.
        let patched: HashSet<String> = patches.iter().map(|r| r.object_id.clone()).collect();
        let task = (state.manager)
            .apply_document_changes_wait(index_name, deletes.clone(), documents.clone(), patches)
            .await
            .map_err(AddDocumentsError::admission_failed)?;
        crate::retry_adoption::track(&task);
        if let Err(source) = state.manager.wait_for_write_durable(&task.id).await {
            return Err(patch_task_error(task.numeric_id, source));
        }
        sync_delete_documents_to_standard_replicas_task_aware(
            state,
            index_name,
            &deletes,
            task.numeric_id,
        )
        .await?;
        let mut copies: Vec<Document> = documents
            .into_iter()
            .filter(|document| !patched.contains(&document.id))
            .collect();
        copies.extend(merged.iter().filter_map(|record| record.take()));
        sync_add_documents_to_standard_replicas(state, index_name, &copies)
            .await
            .map_err(|source| AddDocumentsError::durable_commit_failed(task.numeric_id, source))?;
        trigger_replication(state, index_name, pre_seq, false);
        task.numeric_id
    } else if documents.is_empty() && deletes.is_empty() {
        state
            .manager
            .make_noop_task_durable(index_name)
            .await?
            .numeric_id
    } else if state.manager.ha_log().is_some() && !documents.is_empty() && !deletes.is_empty() {
        // One admission owns all final document changes. Confirmation can time
        // out, but cannot prevent the remainder from reaching the queue.
        let task = state
            .manager
            .admit_ha_document_actions(
                index_name,
                deletes
                    .iter()
                    .cloned()
                    .map(flapjack::index::write_queue::WriteAction::Delete)
                    .chain(
                        documents
                            .iter()
                            .cloned()
                            .map(flapjack::index::write_queue::WriteAction::Upsert),
                    )
                    .collect(),
            )
            .await
            .map_err(AddDocumentsError::admission_failed)?;
        crate::retry_adoption::track(&task);
        state
            .manager
            .wait_for_write_durable(&task.id)
            .await
            .map_err(|source| AddDocumentsError::durable_commit_failed(task.numeric_id, source))?;
        trigger_replication(state, index_name, pre_seq, true);
        task.numeric_id
    } else if documents.is_empty() && !deletes.is_empty() {
        let delete_task =
            delete_documents_durable_task_aware(state, index_name, deletes.clone()).await?;
        sync_delete_documents_to_standard_replicas_task_aware(
            state,
            index_name,
            &deletes,
            delete_task.numeric_id,
        )
        .await?;
        // Deletes committed synchronously — replicate immediately.
        trigger_replication(state, index_name, pre_seq, false);
        delete_task.numeric_id
    } else if !deletes.is_empty() {
        // Commit final deletes and upsert the final document for each saved ID.
        let delete_task =
            delete_documents_durable_task_aware(state, index_name, deletes.clone()).await?;
        sync_delete_documents_to_standard_replicas_task_aware(
            state,
            index_name,
            &deletes,
            delete_task.numeric_id,
        )
        .await?;
        let task = super::add_documents_tracked(state, index_name, documents.clone()).await?;
        sync_add_documents_to_standard_replicas(state, index_name, &documents)
            .await
            .map_err(AddDocumentsError::from)?;
        // Adds are durable — the write queue has committed before we read the oplog.
        trigger_replication(state, index_name, pre_seq, true);
        task.numeric_id
    } else {
        // addObject/updateObject — always upsert (Algolia replaces if objectID exists).
        let task = super::add_documents_tracked(state, index_name, documents.clone()).await?;
        sync_add_documents_to_standard_replicas(state, index_name, &documents)
            .await
            .map_err(AddDocumentsError::from)?;
        trigger_replication(state, index_name, pre_seq, true);
        task.numeric_id
    };

    // Keep usage accounting behavior aligned with the prior single-flush implementation.
    let entry = state
        .usage_counters
        .entry(index_name.to_string())
        .or_default();
    let indexed_count = operation_count.saturating_sub(explicit_delete_count);
    if indexed_count > 0 {
        entry.documents_indexed_total.fetch_add(
            crate::retry_adoption::usage_delta(indexed_count),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    if explicit_delete_count > 0 {
        entry.documents_deleted_total.fetch_add(
            crate::retry_adoption::usage_delta(explicit_delete_count),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    Ok(Some(task_id))
}

/// Execute a single-index batch of document operations (add, update, partial update, delete, clear), enforcing per-record size limits, flushing pending writes, and replicating changes to standard replicas.
///
/// # Arguments
///
/// * `index_name` - Target index for all operations in this batch.
/// * `req` - Batch or legacy add-documents request body.
pub(super) async fn add_documents_batch_impl(
    State(state): State<Arc<AppState>>,
    index_name: String,
    req: AddDocumentsRequest,
) -> Result<Json<AddDocumentsResponse>, AddDocumentsError> {
    let operations = batch_operations_from_request(req)
        .into_iter()
        .enumerate()
        .collect();
    execute_batch_operations(state, index_name, operations).await
}

async fn execute_batch_operations(
    state: Arc<AppState>,
    index_name: String,
    operations: Vec<(usize, BatchOperation)>,
) -> Result<Json<AddDocumentsResponse>, AddDocumentsError> {
    use super::super::replicas::reject_writes_to_virtual_replica;

    reject_writes_to_virtual_replica(&state, &index_name).map_err(AddDocumentsError::Refused)?;

    validate_batch_size(operations.len()).map_err(AddDocumentsError::Refused)?;
    validate_operations(&operations).map_err(AddDocumentsError::Refused)?;
    if state.manager.ha_log().is_some()
        && operations.iter().any(|(_, op)| {
            !matches!(
                op.action.as_str(),
                "addObject"
                    | "updateObject"
                    | "deleteObject"
                    | "partialUpdateObject"
                    | "partialUpdateObjectNoCreate"
            )
        })
    {
        return Err(AddDocumentsError::HaRefused);
    }
    crate::ha_log::admit_document_index(&state.manager, &index_name)
        .map_err(AddDocumentsError::Refused)?;
    state
        .manager
        .create_tenant_with_cause(
            &index_name,
            flapjack::index::manager::CreateCause::WriteTarget,
        )
        .map_err(AddDocumentsError::Refused)?;
    // Keep production logs proportional to HTTP requests, not record count.
    // The previous event lived inside `apply_operation` and produced one line
    // per object (2,148,002 lines in the July 25 reference specimen).
    tracing::info!(
        index_name = %index_name,
        operation_count = operations.len(),
        "Batch request"
    );

    if state
        .manager
        .ha_log()
        .is_some_and(|log| log.config.pipeline_enabled())
        && operations
            .iter()
            .all(|(_, operation)| !operation.action.starts_with("partialUpdate"))
    {
        return super::ha_actions::batch(&state, &index_name, operations).await;
    }
    let mut execution = BatchExecutionState::default();
    for (position, operation) in operations {
        execution
            .apply_operation(&state, &index_name, operation, position)
            .await?;
    }
    crate::latency_middleware::write_validation_finished();
    execution.flush_pending(&state, &index_name).await?;

    Ok(Json(execution.into_response(&state, &index_name).await?))
}

/// Group a multi-index batch while retaining original positions for validation errors.
pub(super) async fn add_documents_multi_index_impl(
    State(state): State<Arc<AppState>>,
    req: AddDocumentsRequest,
) -> Result<Json<AddDocumentsResponse>, AddDocumentsError> {
    let operations = batch_operations_from_request(req)
        .into_iter()
        .enumerate()
        .collect::<Vec<_>>();
    // Validate the original request before grouping can commit any prefix;
    // error positions refer to the caller's original operation order.
    validate_operations(&operations)?;

    let mut grouped_operations: HashMap<String, Vec<(usize, BatchOperation)>> = HashMap::new();
    let mut index_order: Vec<String> = Vec::new();

    for (position, mut operation) in operations {
        let target_index = operation
            .index_name
            .clone()
            .ok_or_else(|| FlapjackError::InvalidQuery("Missing indexName".to_string()))?;
        check_not_paused(&state.paused_indexes, &target_index)?;

        if !grouped_operations.contains_key(&target_index) {
            index_order.push(target_index.clone());
            grouped_operations.insert(target_index.clone(), Vec::new());
        }

        operation.index_name = None;
        grouped_operations
            .get_mut(&target_index)
            .expect("group must exist")
            .push((position, operation));
    }

    let mut all_object_ids: Vec<String> = Vec::new();
    let mut task_ids: HashMap<String, i64> = HashMap::new();
    let mut last_committed_task_id = None;

    for target_index in index_order {
        let requests = grouped_operations.remove(&target_index).unwrap_or_default();
        let response = execute_batch_operations(state.clone(), target_index.clone(), requests)
            .await
            .map_err(|error| error.after_committed_prefix(last_committed_task_id, &task_ids))?;

        match response.0 {
            AddDocumentsResponse::Algolia {
                task_id,
                object_ids,
            } => {
                all_object_ids.extend(object_ids);
                task_ids.insert(target_index, task_id);
                last_committed_task_id = Some(task_id);
            }
            AddDocumentsResponse::MultiIndexAlgolia { .. } => {
                return Err(AddDocumentsError::from(FlapjackError::InvalidQuery(
                    "Unexpected multi-index response while processing grouped batch".to_string(),
                ))
                .after_committed_prefix(last_committed_task_id, &task_ids));
            }
            AddDocumentsResponse::Legacy { .. } => {
                return Err(AddDocumentsError::from(FlapjackError::InvalidQuery(
                    "Unexpected legacy response while processing grouped batch".to_string(),
                ))
                .after_committed_prefix(last_committed_task_id, &task_ids));
            }
        }
    }

    Ok(Json(AddDocumentsResponse::MultiIndexAlgolia {
        task_id: task_ids,
        object_ids: all_object_ids,
    }))
}

/// Spawn a background task to replicate newly committed ops to peers.
///
/// `needs_delay`: if true, waits 300ms for the write queue to flush before
/// reading the oplog. Set false when writes are already committed (sync path).
pub(super) fn trigger_replication(
    state: &Arc<AppState>,
    index_name: &str,
    pre_seq: u64,
    needs_delay: bool,
) {
    let repl_mgr = match &state.replication_manager {
        Some(r) => Arc::clone(r),
        None => return,
    };
    let mgr = Arc::clone(&state.manager);
    let tenant = index_name.to_string();
    let mutation_permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok());
    let Some(mutation_permit) = mutation_permit else {
        tracing::warn!("[REPL] no admitted mutation permit for document replication child");
        return;
    };

    tokio::spawn(async move {
        let _mutation_permit = mutation_permit;
        if needs_delay {
            // Write queue flushes every ~100ms; 300ms gives a comfortable margin.
            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        }
        if let Some(oplog) = mgr.get_oplog(&tenant) {
            match oplog.read_since(pre_seq) {
                Ok(ops) if !ops.is_empty() => {
                    repl_mgr.replicate_ops(&tenant, ops).await;
                }
                Ok(_) => {} // Nothing new (empty write or timing miss — catch-up handles it)
                Err(e) => tracing::warn!("[REPL] failed to read oplog for {}: {}", tenant, e),
            }
        }
    });
}

/// Reconstruct response metadata without re-reading or merging stored records.
pub(crate) struct RetryMetadata {
    pub ids: Vec<String>,
    pub indexed: u64,
    pub deleted: u64,
    pub task_aware: bool,
    pub generated: Vec<usize>,
}
pub(crate) fn retry_metadata(value: serde_json::Value) -> Option<RetryMetadata> {
    let request = serde_json::from_value::<AddDocumentsRequest>(value.clone()).ok();
    let Some(request) = request else {
        let id = Document::object_id_value(value.get("objectID")).ok()??;
        return Some(RetryMetadata {
            ids: vec![id.into_owned()],
            indexed: 0,
            deleted: 0,
            task_aware: true,
            generated: Vec::new(),
        });
    };
    let mut ids = Vec::new();
    let mut generated = Vec::new();
    let mut indexed = 0;
    let mut deleted = 0;
    let mut anonymous = HashMap::<String, usize>::new();
    let mut final_deletes = std::collections::HashSet::new();
    for op in batch_operations_from_request(request) {
        if op.index_name.is_some() {
            return None;
        }
        let mut body = operation_body(&op.action, op.body).ok()?;
        let id = match op.action.as_str() {
            "addObject" => {
                indexed += 1;
                if Document::object_id_value(body.get("objectID"))
                    .ok()?
                    .is_none()
                {
                    generated.push(ids.len());
                }
                added_object_id(&mut body, &mut anonymous).ok()?
            }
            "updateObject" | "partialUpdateObject" | "partialUpdateObjectNoCreate" => {
                indexed += 1;
                required_object_id(&body, &op.action).ok()?
            }
            "deleteObject" => {
                deleted += 1;
                required_object_id(&body, &op.action).ok()?
            }
            _ => return None,
        };
        match op.action.as_str() {
            "deleteObject" => {
                final_deletes.insert(id.clone());
            }
            "partialUpdateObjectNoCreate" => {}
            "partialUpdateObject" if op.create_if_not_exists == Some(false) => {}
            _ => {
                final_deletes.remove(&id);
            }
        }
        ids.push(id);
    }
    Some(RetryMetadata {
        ids,
        indexed,
        deleted,
        task_aware: !final_deletes.is_empty(),
        generated,
    })
}

// Shared with retry responses so anonymous IDs retain the original envelope order.
/// The one place an `addObject` or `updateObject` body becomes its record,
/// for the ordinary and the HA pipeline batch alike: `objectID` names it
/// (generated for an add without one) and every other field, `id` and `_id`
/// included, is kept as sent.
pub(super) fn upsert_document(
    action: &str,
    mut body: HashMap<String, serde_json::Value>,
    anonymous: &mut HashMap<String, usize>,
) -> Result<Document, FlapjackError> {
    let id = if action == "addObject" {
        added_object_id(&mut body, anonymous)?
    } else {
        let id = required_object_id(&body, action)?;
        body.remove("objectID");
        id
    };
    Ok(Document::from_body(id, body))
}

fn added_object_id(
    body: &mut HashMap<String, serde_json::Value>,
    occurrences: &mut HashMap<String, usize>,
) -> Result<String, FlapjackError> {
    let explicit =
        Document::object_id_value(body.get("objectID"))?.map(std::borrow::Cow::into_owned);
    body.remove("objectID");
    Ok(explicit.unwrap_or_else(|| {
        let base = super::auto_id_from_body(body.iter());
        let occurrence = occurrences.entry(base.clone()).or_default();
        let id = if *occurrence == 0 {
            base
        } else {
            format!("{base}_{occurrence}")
        };
        *occurrence += 1;
        id
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use tracing::instrument::WithSubscriber;
    use tracing::subscriber::Interest;
    use tracing::{Event, Metadata, Subscriber};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::{registry::LookupSpan, Layer};

    #[derive(Clone, Default)]
    struct CapturedBatchEvents(Arc<Mutex<Vec<CapturedBatchEvent>>>);

    #[derive(Clone, Debug, Default)]
    struct CapturedBatchEvent {
        message: Option<String>,
        index_name: Option<String>,
        operation_count: Option<u64>,
    }

    impl CapturedBatchEvents {
        fn events(&self) -> Vec<CapturedBatchEvent> {
            self.0.lock().unwrap().clone()
        }
    }

    impl<S> Layer<S> for CapturedBatchEvents
    where
        S: Subscriber + for<'span> LookupSpan<'span>,
    {
        fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
            // Other tests install thread-local dispatchers in the same process. Re-evaluate
            // this capture layer for each event so a callsite first seen elsewhere cannot
            // remain disabled, without rebuilding tracing's process-wide interest cache.
            Interest::sometimes()
        }

        fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
            let mut captured = CapturedBatchEvent::default();
            event.record(&mut captured);
            self.0.lock().unwrap().push(captured);
        }
    }

    impl tracing::field::Visit for CapturedBatchEvent {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            match field.name() {
                "message" => self.message = Some(value.to_string()),
                "index_name" => self.index_name = Some(value.to_string()),
                _ => {}
            }
        }

        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            if field.name() == "operation_count" {
                self.operation_count = Some(value);
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let value = format!("{value:?}").trim_matches('"').to_string();
            match field.name() {
                "message" if self.message.is_none() => self.message = Some(value),
                "index_name" if self.index_name.is_none() => self.index_name = Some(value),
                _ => {}
            }
        }
    }

    fn legacy_doc(id: &str) -> HashMap<String, serde_json::Value> {
        HashMap::from([(
            "objectID".to_string(),
            serde_json::Value::String(id.to_string()),
        )])
    }

    fn document(id: &str) -> Document {
        Document::from_json(&serde_json::json!({ "_id": id })).expect("valid test document")
    }

    fn three_adds_request() -> AddDocumentsRequest {
        AddDocumentsRequest::Batch {
            requests: vec![
                BatchOperation {
                    action: "addObject".to_string(),
                    index_name: None,
                    body: Some(legacy_doc("one")),
                    create_if_not_exists: None,
                },
                BatchOperation {
                    action: "addObject".to_string(),
                    index_name: None,
                    body: Some(legacy_doc("two")),
                    create_if_not_exists: None,
                },
                BatchOperation {
                    action: "addObject".to_string(),
                    index_name: None,
                    body: Some(legacy_doc("three")),
                    create_if_not_exists: None,
                },
            ],
        }
    }

    /// TODO: Document batch_operations_from_legacy_request_wraps_docs_as_add_object_actions.
    #[test]
    fn batch_operations_from_legacy_request_wraps_docs_as_add_object_actions() {
        let operations = batch_operations_from_request(AddDocumentsRequest::Legacy {
            documents: vec![legacy_doc("one"), legacy_doc("two")],
        });

        assert_eq!(operations.len(), 2);
        assert_eq!(operations[0].action, "addObject");
        assert_eq!(
            operations[0]
                .body
                .as_ref()
                .and_then(|body| body.get("objectID"))
                .and_then(|value| value.as_str()),
            Some("one")
        );
        assert_eq!(operations[1].action, "addObject");
    }

    #[test]
    fn pending_batch_operations_drain_resets_counts() {
        let mut pending = PendingBatchOperations::default();
        pending.push_document(document("delete-me"));
        pending.record_operation();
        pending.push_explicit_delete("delete-me".to_string());
        pending.record_operation();
        pending.push_document(document("keep-me"));
        pending.record_operation();

        let drained = pending.drain();

        assert_eq!(drained.deletes, vec!["delete-me"]);
        assert_eq!(drained.documents.len(), 1);
        assert_eq!(drained.explicit_delete_count, 1);
        assert_eq!(drained.operation_count, 3);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn multi_object_request_emits_one_batch_info_summary() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
        let captured = CapturedBatchEvents::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let request = three_adds_request();

        let result = add_documents_batch_impl(State(state), "log_contract".to_string(), request)
            .with_subscriber(subscriber)
            .await;
        assert!(result.is_ok(), "batch fixture must commit successfully");

        let events = captured.events();
        let summaries: Vec<_> = events
            .iter()
            .filter(|event| event.message.as_deref() == Some("Batch request"))
            .collect();
        assert_eq!(
            summaries.len(),
            1,
            "one HTTP batch must emit exactly one INFO summary: {events:?}",
        );
        let summary = summaries[0];
        assert_eq!(
            summary.operation_count,
            Some(3),
            "summary must retain useful batch cardinality: {events:?}",
        );
        assert_eq!(
            summary.index_name.as_deref(),
            Some("log_contract"),
            "summary must retain index context: {events:?}",
        );
        assert!(
            !events
                .iter()
                .any(|event| event.message.as_deref() == Some("Batch operation:")),
            "the prior per-object INFO event must not survive: {events:?}",
        );
    }
}

#[cfg(test)]
mod geo_auto_id_tests {
    use super::*;
    #[test]
    fn geo_admission_batch_hashes_auto_id_only_for_invalid_location() {
        for (geoloc, expected_calls) in [
            (serde_json::json!({"lat":0,"lng":0}), 0),
            (serde_json::json!({"lat":"0","lng":0}), 1),
        ] {
            let body = HashMap::from([
                ("title".into(), serde_json::json!("auto")),
                ("_geoloc".into(), geoloc),
            ]);
            let expected_id = super::super::auto_id_from_body(body.iter());
            super::super::GEO_AUTO_ID_CALLS.with(|calls| calls.set(0));
            let operation = BatchOperation {
                action: "addObject".into(),
                index_name: None,
                create_if_not_exists: None,
                body: Some(body),
            };
            let result = validate_operations(&[(0, operation)]);
            assert_eq!(super::super::GEO_AUTO_ID_CALLS.with(|calls| calls.get()), expected_calls, "valid geo preflight must not serialize/hash the whole record just for an unused error ID");
            if expected_calls == 0 {
                result.unwrap();
            } else {
                let message = result.unwrap_err().to_string();
                assert!(
                    message.contains(&expected_id) && message.contains("_geoloc.lat"),
                    "{message}"
                );
            }
        }
    }
}
