//! Preserve non-partial batch actions until the ordered HA worker numbers them.
use super::*;
use crate::dto::BatchOperation;
use flapjack::index::{ha_log::task_numbers::retry_results::Capture, write_queue::WriteAction};
use std::collections::HashMap;

pub(super) async fn batch(
    state: &Arc<AppState>,
    index: &str,
    operations: Vec<(usize, BatchOperation)>,
) -> Result<Json<AddDocumentsResponse>, AddDocumentsError> {
    let mut actions = Vec::with_capacity(operations.len());
    let mut ids = Vec::with_capacity(operations.len());
    let mut anonymous = HashMap::new();
    let mut deleted = 0;
    for (position, operation) in operations {
        let body = batch::operation_body(&operation.action, operation.body)?;
        let (id, action) = match operation.action.as_str() {
            "deleteObject" => {
                let id = batch::required_object_id(&body, &operation.action)?;
                deleted += 1;
                (id.clone(), WriteAction::Delete(id))
            }
            "addObject" | "updateObject" => {
                let document = batch::upsert_document(&operation.action, body, &mut anonymous)?;
                validate_prepared_document(state, index, &document, Some(position))?;
                (document.id.clone(), WriteAction::Upsert(document))
            }
            _ => return Err(AddDocumentsError::HaRefused),
        };
        ids.push(id);
        actions.push(action);
    }
    // All preflight completes before a task can be admitted.
    crate::latency_middleware::write_validation_finished();
    Capture::ordered_operations();
    let task = state
        .manager
        .admit_ha_document_actions(index, actions)
        .await
        .map_err(AddDocumentsError::admission_failed)?;
    crate::retry_adoption::track(&task);
    if let Err(error) = state.manager.wait_for_write_durable(&task.id).await {
        return Err(AddDocumentsError::durable_commit_failed(
            task.numeric_id,
            error,
        ));
    }
    let counters = state.usage_counters.entry(index.to_owned()).or_default();
    counters.documents_indexed_total.fetch_add(
        crate::retry_adoption::usage_delta((ids.len() - deleted) as u64),
        std::sync::atomic::Ordering::Relaxed,
    );
    counters.documents_deleted_total.fetch_add(
        crate::retry_adoption::usage_delta(deleted as u64),
        std::sync::atomic::Ordering::Relaxed,
    );
    Ok(Json(AddDocumentsResponse::Algolia {
        task_id: task.numeric_id,
        object_ids: ids,
    }))
}
