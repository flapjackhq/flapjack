//! Axum handlers for querying indexing-task status with an Algolia-compatible response shape.
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Serialize;
use std::sync::Arc;
use utoipa::ToSchema;

#[path = "tasks_frontier.rs"]
mod frontier;

use super::AppState;
use crate::auth::RequestKey;
use crate::error_response::HandlerError;
use axum::http::StatusCode;
use flapjack::error::FlapjackError;
use flapjack::index::version_store::{ClientTaskRead, VersionStore};
use flapjack::index::write_queue::{delete_term_observation, DeleteTermObservation};
use flapjack::types::{TaskInfo, TaskStatus};

#[derive(Debug, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AlgoliaTaskResponse {
    pub status: String,
    pub pending_task: bool,
    /// Last source row, or the log tail captured when a no-row HA task was accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_seq: Option<u64>,
    /// Known commit rejections. Omitted when historical storage cannot prove it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_count: Option<usize>,
}

/// Standard safe terminal-task error; diagnostics remain internal.
#[derive(Serialize, ToSchema)]
pub struct TaskErrorResponse {
    pub message: String,
    #[schema(example = 400)]
    pub status: u16,
    /// move_failed promises both indexes unchanged; task_failed does not.
    #[schema(example = "move_failed")]
    pub code: String,
}

/// Get task status by ID
#[utoipa::path(
    get,
    path = "/1/task/{task_id}",
    tag = "tasks",
    params(
        ("task_id" = String, Path, description = "Task ID")
    ),
    responses(
        (status = 200, description = "Task status and results", body = AlgoliaTaskResponse),
        (status = 400, description = "Task failed (task_failed), or MOVE failed with both indexes unchanged (move_failed)", body = TaskErrorResponse),
        (status = 404, description = "Task not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_task(
    State(state): State<Arc<AppState>>,
    Path(task_id): Path<String>,
    key: RequestKey,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    let task = if state.manager.ha_log().is_some() {
        match state.manager.ha_client_task(None, &task_id) {
            Ok(task) if task.index_names().any(|index| key.allows_index(index)) => task,
            Ok(_) | Err(FlapjackError::TaskNotFound(_)) => {
                return frontier::global_miss(&state, &key, task_id).await
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        state.manager.get_task(&task_id)?
    };
    if !task.index_names().any(|index| key.allows_index(index)) {
        return Err(FlapjackError::TaskNotFound(task_id).into());
    }
    trace_delete_term_observation(&task);
    let published = match state
        .manager
        .ha_log()
        .map(|log| log.task_published(&task))
        .transpose()
    {
        Ok(published) => published,
        Err(FlapjackError::TaskNotFound(_)) => {
            return frontier::global_miss(&state, &key, task.id.clone()).await
        }
        Err(error) => return Err(error.into()),
    };
    let mut result = task_response(&task)?;
    if let Some(published) = published {
        result.source_seq = task.ha_source_seq();
        if !published {
            result.status = "notPublished".into();
            result.pending_task = true;
        }
    }
    Ok(Json(result))
}

/// Get task status for a specific index
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/task/{task_id}",
    tag = "tasks",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("task_id" = String, Path, description = "Task ID")
    ),
    responses(
        (status = 200, description = "Task status and results", body = AlgoliaTaskResponse),
        (status = 400, description = "Task failed (task_failed), or MOVE failed with both indexes unchanged (move_failed)", body = TaskErrorResponse),
        (status = 404, description = "Task not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_task_for_index(
    State(state): State<Arc<AppState>>,
    Path((index_name, task_id)): Path<(String, String)>,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    // A registered primary owns its task namespace independently of its settings
    // file (including a failed settings task). Only view names need resolution.
    let index_name = if state
        .manager
        .ha_log()
        .is_some_and(|log| !log.contains_index(&index_name))
    {
        state
            .manager
            .ha_replica_primary(&index_name)?
            .unwrap_or(index_name)
    } else {
        index_name
    };
    let full_task_id = if task_id.starts_with("task_") {
        task_id.clone()
    } else {
        format!("task_{}_{}", index_name, task_id)
    };

    // The canonical task records its owner before its final underscore. An
    // index prefix is not an owner: a and a_b are separate task namespaces.
    let task = if state.manager.ha_log().is_some() {
        match state.manager.ha_client_task(Some(&index_name), &task_id) {
            Ok(task) => task,
            Err(FlapjackError::TaskNotFound(_)) => {
                return ha_client_task_after_restart(&state, &index_name, task_id).await;
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        // The name becomes a folder path in the fallback below: refuse it first.
        if flapjack::validate_index_name(&index_name).is_err() {
            return Err(FlapjackError::TaskNotFound(task_id).into());
        }
        match state
            .manager
            .get_task(&full_task_id)
            .or_else(|_| state.manager.get_task(&task_id))
        {
            Ok(task) if task.id.starts_with("task_") && task.owns_index(&index_name) => task,
            // The id floor is per index: after a restart another index can be
            // issued a number this index stored. Its task is a miss here.
            Ok(_) | Err(FlapjackError::TaskNotFound(_)) => {
                return client_task_after_restart(&state, &index_name, task_id).await;
            }
            Err(error) => return Err(error.into()),
        }
    };

    if !task.id.starts_with("task_") || !task.owns_index(&index_name) {
        return Err(FlapjackError::TaskNotFound(task_id).into());
    }

    trace_delete_term_observation(&task);
    let published = match state
        .manager
        .ha_log()
        .map(|log| log.task_published(&task))
        .transpose()
    {
        Ok(published) => published,
        // Memory holds it under another registration generation (an earlier
        // writer's task, or this one's before a takeover): read the table.
        Err(FlapjackError::TaskNotFound(_)) => {
            return ha_client_task_after_restart(&state, &index_name, task_id).await;
        }
        Err(error) => return Err(error.into()),
    };
    let mut result = task_response(&task)?;
    if let Some(published) = published {
        result.source_seq = task.ha_source_seq();
        if !published {
            result.status = "notPublished".into();
            result.pending_task = true;
        }
    }
    Ok(Json(result))
}

/// Memory no longer holds this id (restart, or 1,000 later tasks): answer from
/// the index's `client_tasks` table. A row is a finished record write. A busy or
/// failing store answers `notPublished` so the client polls again, never 404.
async fn client_task_after_restart(
    state: &AppState,
    index_name: &str,
    task_id: String,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    let Ok(number) = task_id.parse::<i64>() else {
        return Err(FlapjackError::TaskNotFound(task_id).into());
    };
    let index_path = state.manager.base_path.join(index_name);
    let read =
        tokio::task::spawn_blocking(move || VersionStore::read_client_task(&index_path, number))
            .await
            .unwrap_or(ClientTaskRead::Busy);
    let (status, pending_task) = match read {
        ClientTaskRead::Published(_) => ("published", false),
        ClientTaskRead::Busy => ("notPublished", true),
        ClientTaskRead::Unknown => return Err(FlapjackError::TaskNotFound(task_id).into()),
    };
    Ok(Json(AlgoliaTaskResponse {
        status: status.into(),
        pending_task,
        source_seq: None,
        rejected_count: None,
    }))
}

/// An HA engine's task read for an id memory does not hold for this index:
/// its `client_tasks` row if native applied and remote confirmed both cover it,
/// otherwise 404 only from the admitted writer after a log-end probe.
pub(super) async fn ha_client_task_after_restart(
    state: &AppState,
    index_name: &str,
    task_id: String,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    use flapjack::index::ha_log::task_numbers::HaTaskRead;
    // The name becomes a folder path in the table read: refuse it first.
    let Some(log) = state
        .manager
        .ha_log()
        .filter(|_| flapjack::validate_index_name(index_name).is_ok())
    else {
        return Err(FlapjackError::TaskNotFound(task_id).into());
    };
    let number = frontier::number_for_index(index_name, &task_id)
        .ok_or_else(|| FlapjackError::TaskNotFound(task_id.clone()))?;
    let writer = log.writer_read_proof(index_name);
    let history = async {
        #[cfg(test)]
        super::read_frontier_tests::at(state, "history", 0).await;
        log.client_task_after_restart(&state.manager, index_name, &number)
            .await
    };
    let read = if let Some(proof) = writer {
        // Preserve the writer's existing disk/500ms unknown-history probe path.
        // Revalidate the pre-lookup identity before any absence response.
        let read = history.await;
        if !matches!(read, HaTaskRead::Published(_)) {
            proof
                .check(log)
                .map_err(|_| FlapjackError::IndexPaused(index_name.into()))?;
        }
        read
    } else {
        let deadline = flapjack::index::ha_log::HaLog::read_miss_deadline();
        let history_proof = log.task_history_read_proof(index_name, deadline);
        let (mut read, pending_apply) = match tokio::time::timeout_at(deadline, history).await {
            Ok(read) => (read, false),
            Err(_) if log.task_apply_pending(index_name) => (HaTaskRead::NotPublished, true),
            Err(_) => return Err(FlapjackError::IndexPaused(index_name.into()).into()),
        };
        #[cfg(test)]
        super::read_frontier_tests::at(state, "task-history-ready", 0).await;
        if read == HaTaskRead::NotPublished && (pending_apply || log.task_apply_pending(index_name))
        {
            return frontier::pending_after_apply(state, index_name, &number, deadline).await;
        }
        // A published row already proves both applied and confirmed coverage.
        // The miss budget bounds absence work, not that positive evidence.
        if matches!(read, HaTaskRead::Published(_)) {
            history_proof
                .ok_or_else(|| FlapjackError::IndexPaused(index_name.into()))?
                .check_current(log)?;
        } else if tokio::time::Instant::now() >= deadline {
            let sequence = history_proof
                .filter(|_| read == HaTaskRead::NotPublished)
                .and_then(|proof| proof.try_resident_task_sequence(log, &state.manager, &number))
                .ok_or_else(|| FlapjackError::IndexPaused(index_name.into()))?;
            read = HaTaskRead::Published(sequence);
        }
        if read == HaTaskRead::NotPublished {
            match log.read_task_frontier(index_name, deadline).await? {
                flapjack::index::ha_log::TaskReadFrontier::Pending => {
                    return frontier::pending_after_apply(state, index_name, &number, deadline)
                        .await;
                }
                flapjack::index::ha_log::TaskReadFrontier::End(proof) => {
                    proof.check(log)?;
                    read = tokio::time::timeout_at(
                        deadline,
                        log.client_task_after_restart(&state.manager, index_name, &number),
                    )
                    .await
                    .map_err(|_| FlapjackError::IndexPaused(index_name.into()))?;
                    #[cfg(test)]
                    super::read_frontier_tests::at(state, "task-frontier-history-ready", 0).await;
                    if matches!(read, HaTaskRead::Published(_)) {
                        proof.check_current(log)?;
                    } else {
                        proof.check(log)?;
                    }
                }
                flapjack::index::ha_log::TaskReadFrontier::Writer => {
                    let proof = log
                        .writer_read_proof(index_name)
                        .ok_or_else(|| FlapjackError::IndexPaused(index_name.into()))?;
                    read = tokio::time::timeout_at(
                        deadline,
                        log.client_task_after_restart(&state.manager, index_name, &number),
                    )
                    .await
                    .map_err(|_| FlapjackError::IndexPaused(index_name.into()))?;
                    proof
                        .check(log)
                        .map_err(|_| FlapjackError::IndexPaused(index_name.into()))?;
                }
            }
        }
        read
    };
    let (status, pending_task, source_seq) = match read {
        HaTaskRead::Published(last_seq) => ("published", false, Some(last_seq)),
        HaTaskRead::NotPublished => ("notPublished", true, None),
        HaTaskRead::Unknown => return Err(FlapjackError::TaskNotFound(task_id).into()),
    };
    Ok(Json(AlgoliaTaskResponse {
        status: status.into(),
        pending_task,
        source_seq,
        rejected_count: None,
    }))
}

fn trace_delete_term_observation(task: &TaskInfo) -> DeleteTermObservation {
    let observation = delete_term_observation(task);
    tracing::debug!(
        task_id = task.id,
        explicit_delete_actions = observation.explicit_delete_actions,
        document_write_delete_terms = observation.document_write_delete_terms,
        "task write-preparation observation"
    );
    observation
}

fn task_response(task: &TaskInfo) -> Result<AlgoliaTaskResponse, HandlerError> {
    let mut response = map_task_status_to_algolia(&task.status)?;
    // Match the completed-write validator: either count or details prove failure.
    response.rejected_count = Some(task.rejected_count.max(task.rejected_documents.len()));
    Ok(response)
}

pub(crate) fn map_task_status_to_algolia(
    task_status: &TaskStatus,
) -> Result<AlgoliaTaskResponse, HandlerError> {
    Ok(match task_status {
        TaskStatus::Enqueued | TaskStatus::Processing => AlgoliaTaskResponse {
            status: "notPublished".to_string(),
            pending_task: true,
            source_seq: None,
            rejected_count: None,
        },
        TaskStatus::Failed(message) if message.starts_with(super::indices::MOVE_FAILED_PREFIX) => {
            // Only the MOVE owner's pre-activation failure marker promises
            // that both indexes are unchanged. Generic task failures do not.
            return Err(HandlerError::coded(
                StatusCode::BAD_REQUEST,
                "move_failed",
                "The move failed.",
            ));
        }
        TaskStatus::Failed(_) => {
            return Err(HandlerError::coded(
                StatusCode::BAD_REQUEST,
                "task_failed",
                "The task failed.",
            ))
        }
        TaskStatus::Succeeded => AlgoliaTaskResponse {
            status: "published".to_string(),
            pending_task: false,
            source_seq: None,
            rejected_count: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn maps_enqueued_and_processing_to_pending_not_published() {
        let enqueued = map_task_status_to_algolia(&TaskStatus::Enqueued)
            .unwrap_or_else(|_| panic!("pending status must map"));
        assert_eq!(enqueued.status, "notPublished");
        assert!(enqueued.pending_task);

        let processing = map_task_status_to_algolia(&TaskStatus::Processing)
            .unwrap_or_else(|_| panic!("processing status must map"));
        assert_eq!(processing.status, "notPublished");
        assert!(processing.pending_task);
    }

    #[test]
    fn maps_success_to_published_and_failure_to_error() {
        let succeeded = map_task_status_to_algolia(&TaskStatus::Succeeded)
            .unwrap_or_else(|_| panic!("success status must map"));
        assert_eq!(succeeded.status, "published");
        assert!(!succeeded.pending_task);

        let failed = map_task_status_to_algolia(&TaskStatus::Failed("boom".to_string()));
        assert!(failed.is_err());
    }

    #[test]
    fn failed_background_task_never_reports_published() {
        let failed = map_task_status_to_algolia(&TaskStatus::Failed("rebuild failed".into()));
        assert_eq!(
            failed.unwrap_err().into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn task_observation_consumer_accepts_public_typed_seam() {
        let task = TaskInfo::new("task_observation".to_string(), 1, 0);
        assert_eq!(
            trace_delete_term_observation(&task),
            DeleteTermObservation {
                explicit_delete_actions: 0,
                document_write_delete_terms: 0,
            }
        );
    }
}
