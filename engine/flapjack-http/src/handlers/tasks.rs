//! Axum handlers for querying indexing-task status with an Algolia-compatible response shape.
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Serialize;
use std::sync::Arc;
use utoipa::ToSchema;

use super::AppState;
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
        (status = 404, description = "Task not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_task(
    State(state): State<Arc<AppState>>,
    Path(task_id): Path<String>,
) -> Result<Json<AlgoliaTaskResponse>, FlapjackError> {
    let task = if state.manager.ha_log().is_some() {
        state.manager.ha_client_task(None, &task_id)?
    } else {
        state.manager.get_task(&task_id)?
    };
    trace_delete_term_observation(&task);
    let published = state
        .manager
        .ha_log()
        .map(|log| log.task_published(&task))
        .transpose()?;
    let mut result = map_task_status_to_algolia(&task.status)?;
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
        (status = 404, description = "Task not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_task_for_index(
    State(state): State<Arc<AppState>>,
    Path((index_name, task_id)): Path<(String, String)>,
) -> Result<Json<AlgoliaTaskResponse>, FlapjackError> {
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

    // Validate the task belongs to this index.
    // Task IDs have the format "task_{index_name}_{uuid}", so check that
    // the expected prefix matches. We can't naively split on '_' because
    // index names themselves may contain underscores.
    let expected_prefix = format!("task_{}_", index_name);
    let task = if state.manager.ha_log().is_some() {
        match state.manager.ha_client_task(Some(&index_name), &task_id) {
            Ok(task) => task,
            Err(FlapjackError::TaskNotFound(_)) => {
                return ha_client_task_after_restart(&state, &index_name, task_id).await;
            }
            Err(error) => return Err(error),
        }
    } else {
        // The name becomes a folder path in the fallback below: refuse it first.
        if flapjack::validate_index_name(&index_name).is_err() {
            return Err(FlapjackError::TaskNotFound(task_id));
        }
        match state
            .manager
            .get_task(&full_task_id)
            .or_else(|_| state.manager.get_task(&task_id))
        {
            Ok(task) if task.id.starts_with(&expected_prefix) => task,
            // The id floor is per index: after a restart another index can be
            // issued a number this index stored. Its task is a miss here.
            Ok(_) | Err(FlapjackError::TaskNotFound(_)) => {
                return client_task_after_restart(&state, &index_name, task_id).await;
            }
            Err(error) => return Err(error),
        }
    };

    if !task.id.starts_with(&expected_prefix) {
        return Err(FlapjackError::TaskNotFound(task_id));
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
        Err(error) => return Err(error),
    };
    let mut result = map_task_status_to_algolia(&task.status)?;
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
) -> Result<Json<AlgoliaTaskResponse>, FlapjackError> {
    let Ok(number) = task_id.parse::<i64>() else {
        return Err(FlapjackError::TaskNotFound(task_id));
    };
    let index_path = state.manager.base_path.join(index_name);
    let read =
        tokio::task::spawn_blocking(move || VersionStore::read_client_task(&index_path, number))
            .await
            .unwrap_or(ClientTaskRead::Busy);
    let (status, pending_task) = match read {
        ClientTaskRead::Published(_) => ("published", false),
        ClientTaskRead::Busy => ("notPublished", true),
        ClientTaskRead::Unknown => return Err(FlapjackError::TaskNotFound(task_id)),
    };
    Ok(Json(AlgoliaTaskResponse {
        status: status.into(),
        pending_task,
        source_seq: None,
    }))
}

/// An HA engine's task read for an id memory does not hold for this index:
/// its `client_tasks` row if native applied and remote confirmed both cover it,
/// otherwise 404 only from the admitted writer after a log-end probe.
async fn ha_client_task_after_restart(
    state: &AppState,
    index_name: &str,
    task_id: String,
) -> Result<Json<AlgoliaTaskResponse>, FlapjackError> {
    use flapjack::index::ha_log::task_numbers::HaTaskRead;
    // The name becomes a folder path in the table read: refuse it first.
    let Some(log) = state
        .manager
        .ha_log()
        .filter(|_| flapjack::validate_index_name(index_name).is_ok())
    else {
        return Err(FlapjackError::TaskNotFound(task_id));
    };
    let (status, pending_task, source_seq) = match log
        .client_task_after_restart(&state.manager, index_name, &task_id)
        .await
    {
        HaTaskRead::Published(last_seq) => ("published", false, Some(last_seq)),
        HaTaskRead::NotPublished => ("notPublished", true, None),
        HaTaskRead::Unknown => return Err(FlapjackError::TaskNotFound(task_id)),
    };
    Ok(Json(AlgoliaTaskResponse {
        status: status.into(),
        pending_task,
        source_seq,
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

pub(crate) fn map_task_status_to_algolia(
    task_status: &TaskStatus,
) -> Result<AlgoliaTaskResponse, FlapjackError> {
    Ok(match task_status {
        TaskStatus::Enqueued | TaskStatus::Processing => AlgoliaTaskResponse {
            status: "notPublished".to_string(),
            pending_task: true,
            source_seq: None,
        },
        TaskStatus::Failed(message) if message.starts_with(super::indices::MOVE_FAILED_PREFIX) => {
            return Err(FlapjackError::InvalidQuery(message.clone()))
        }
        TaskStatus::Failed(message) => return Err(FlapjackError::Io(message.clone())),
        TaskStatus::Succeeded => AlgoliaTaskResponse {
            status: "published".to_string(),
            pending_task: false,
            source_seq: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_enqueued_and_processing_to_pending_not_published() {
        let enqueued = map_task_status_to_algolia(&TaskStatus::Enqueued).unwrap();
        assert_eq!(enqueued.status, "notPublished");
        assert!(enqueued.pending_task);

        let processing = map_task_status_to_algolia(&TaskStatus::Processing).unwrap();
        assert_eq!(processing.status, "notPublished");
        assert!(processing.pending_task);
    }

    #[test]
    fn maps_success_to_published_and_failure_to_error() {
        let succeeded = map_task_status_to_algolia(&TaskStatus::Succeeded).unwrap();
        assert_eq!(succeeded.status, "published");
        assert!(!succeeded.pending_task);

        let failed = map_task_status_to_algolia(&TaskStatus::Failed("boom".to_string()));
        assert!(failed.is_err());
    }

    #[test]
    fn failed_background_task_never_reports_published() {
        let failed = map_task_status_to_algolia(&TaskStatus::Failed("rebuild failed".into()));
        assert_eq!(
            failed.unwrap_err().status_code(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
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
