//! Stub summary for engine/flapjack-http/src/handlers/objects/mod.rs.
pub(crate) mod batch;
mod ha_actions;
mod read_frontier;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    Extension, Json,
};
use std::{collections::HashMap, sync::Arc};

use super::replicas::{
    is_virtual_settings_only_index, reject_writes_to_virtual_replica,
    sync_add_documents_to_standard_replicas, sync_delete_documents_to_standard_replicas,
};
use super::AppState;
use crate::auth::AuthenticatedAppId;
use crate::dto::{
    AddDocumentsRequest, AddDocumentsResponse, BatchWriteResponse, DeleteByQueryRequest,
    DeleteObjectResponse, GetObjectsRequest, GetObjectsResponse, PartialUpdateObjectResponse,
    PutObjectResponse, SaveObjectResponse,
};
use crate::pause_registry::check_not_paused;
use flapjack::error::FlapjackError;
use flapjack::types::{Document, FieldValue, TaskInfo};

use flapjack::types::field_value_to_json_value;

use flapjack::index::record_size::{max_record_bytes, record_size_message};

pub(super) fn check_record_size<T: serde::Serialize>(doc: &T) -> Result<(), FlapjackError> {
    check_record_size_at(doc, None, None)
}

fn record_size_error(
    size: usize,
    max: usize,
    position: Option<usize>,
    object_id: Option<&str>,
) -> FlapjackError {
    FlapjackError::InvalidQuery(record_size_message(size, max, position, object_id))
}

pub(super) fn check_record_size_at<T: serde::Serialize>(
    doc: &T,
    position: Option<usize>,
    object_id: Option<&str>,
) -> Result<(), FlapjackError> {
    let size = serde_json::to_vec(doc)?.len();
    let limit = max_record_bytes();
    if size > limit {
        return Err(record_size_error(size, limit, position, object_id));
    }
    Ok(())
}

/// New client/private-import admission only. Replay and snapshot owners never call this.
pub(crate) fn validate_geoloc_admission(
    object_id: impl FnOnce() -> String,
    value: Option<&FieldValue>,
) -> Result<(), FlapjackError> {
    let Some(value) = value else {
        return Ok(());
    };
    let points = match value {
        FieldValue::Array(points) => points.as_slice(),
        point => std::slice::from_ref(point),
    };
    for (position, point) in points.iter().enumerate() {
        let FieldValue::Object(fields) = point else {
            continue;
        };
        for (name, bound) in [("lat", 90.0), ("lng", 180.0)] {
            let Some(coordinate) = fields.get(name) else {
                continue;
            };
            let number = match coordinate {
                FieldValue::Integer(number) => Some(*number as f64),
                FieldValue::Float(number) => Some(*number),
                _ => None,
            };
            if !number
                .is_some_and(|number| number.is_finite() && (-bound..=bound).contains(&number))
            {
                let field = if matches!(value, FieldValue::Array(_)) {
                    format!("_geoloc[{position}].{name}")
                } else {
                    format!("_geoloc.{name}")
                };
                let object_id = object_id();
                return Err(FlapjackError::InvalidQuery(format!(
                    "Invalid {field} for objectID '{object_id}': expected a finite number within [-{bound},{bound}]"
                )));
            }
        }
    }
    Ok(())
}

/// Validate incoming JSON without converting or cloning the rest of the record.
fn validate_geo_body(
    object_id: impl FnOnce() -> String,
    value: Option<&serde_json::Value>,
) -> Result<(), FlapjackError> {
    let geoloc = value.and_then(flapjack::types::json_value_to_field_value);
    validate_geoloc_admission(object_id, geoloc.as_ref())
}

/// A partial Add/AddUnique introduces its value; Remove and numeric operations
/// do not introduce a location. Existing stored locations are not re-admitted.
fn validate_geo_patch(
    object_id: impl FnOnce() -> String,
    value: Option<&serde_json::Value>,
) -> Result<(), FlapjackError> {
    let value = match value {
        Some(value) if flapjack::index::partial_update::is_operation(value) => {
            match value["_operation"].as_str() {
                Some("Add" | "AddUnique") => value.get("value"),
                _ => None,
            }
        }
        value => value,
    };
    validate_geo_body(object_id, value)
}

/// Reject the same document-size failure the worker would otherwise record as
/// a rejected document inside a successful task. Use the loaded core budget,
/// including for legacy records grown through batch partial updates.
pub(super) fn validate_prepared_document(
    state: &AppState,
    index_name: &str,
    document: &Document,
    position: Option<usize>,
) -> Result<(), FlapjackError> {
    let index = state.manager.get_or_load(index_name)?;
    let value = document.to_json();
    let size = serde_json::to_vec(&value)?.len();
    match index.memory_budget().validate_document_size(size) {
        Err(FlapjackError::DocumentTooLarge { size, max }) => {
            return Err(record_size_error(size, max, position, Some(&document.id)));
        }
        result => result?,
    }
    #[cfg(feature = "vector-search")]
    validate_document_vectors(state, index_name, &value)?;
    Ok(())
}

#[cfg(feature = "vector-search")]
fn validate_document_vectors(
    state: &AppState,
    index_name: &str,
    value: &serde_json::Value,
) -> Result<(), FlapjackError> {
    use flapjack::vector::{config::EmbedderConfig, vectors_field::extract_vectors};

    let Some(vectors) =
        extract_vectors(value).map_err(|error| FlapjackError::InvalidQuery(error.to_string()))?
    else {
        return Ok(());
    };
    let settings = state.manager.get_settings(index_name);
    for (name, vector) in vectors {
        let config = settings
            .as_ref()
            .and_then(|settings| settings.embedders.as_ref())
            .and_then(|configs| configs.get(&name))
            .and_then(|value| serde_json::from_value::<EmbedderConfig>(value.clone()).ok());
        // Match the worker: only configured embedders interpret vector entries.
        let Some(config) = config else {
            continue;
        };
        let vector = vector
            .map_err(|error| FlapjackError::InvalidQuery(format!("embedder '{name}': {error}")))?;
        if let Some(expected) = config.dimensions {
            if vector.len() != expected {
                return Err(FlapjackError::InvalidQuery(format!(
                    "embedder '{name}': expected {expected} dimensions, got {}",
                    vector.len()
                )));
            }
        }
    }
    Ok(())
}

/// A patch task the write thread refused answers 400 with no taskID, as a
/// check before admission would. A merged record that failed the size,
/// budget or vector check applied nothing from its operation; one that failed
/// conversion is rejected alone, as a save is, and the rest of the operation
/// commits (and is not copied to standard replicas). Any other failure keeps
/// the accepted task's ID.
fn patch_task_error(task_id: i64, source: FlapjackError) -> AddDocumentsError {
    match source {
        FlapjackError::InvalidDocument(_) => AddDocumentsError::Rejected(source),
        source => AddDocumentsError::durable_commit_failed(task_id, source),
    }
}

#[cfg(test)]
thread_local! {
    static GEO_AUTO_ID_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Derive a deterministic 32-character hex object ID from a document body.
///
/// PL-8 / ADR 0005: nginx does not retry POST writes across upstream failover,
/// so client retries of the same body must upsert (not duplicate). Hashing the
/// canonical body keeps that property without persisting any per-request state.
///
/// Callers must remove the client-supplied `objectID` before invoking this
/// helper — both the single-record and batch auto-ID paths already do so. Any
/// other attribute, `id` included, is ordinary content and part of the hash.
///
/// Canonical form: copy entries into a `BTreeMap` so iteration is sorted by
/// key, serialize via `serde_json::to_vec`, then take the SHA-256 digest and
/// keep the first 32 hex characters (matching UUID length).
pub(crate) fn auto_id_from_body<'a, I, V>(entries: I) -> String
where
    I: IntoIterator<Item = (&'a String, V)>,
    V: serde::Serialize + 'a,
{
    #[cfg(test)]
    GEO_AUTO_ID_CALLS.with(|calls| calls.set(calls.get() + 1));
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let canonical: BTreeMap<&str, serde_json::Value> = entries
        .into_iter()
        .map(|(k, v)| {
            (
                k.as_str(),
                serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
            )
        })
        .collect();
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:02x}", byte);
    }
    hex.truncate(32);
    hex
}

#[cfg(test)]
use flapjack::index::partial_update::{apply_operation, is_operation, merge_partial_update};
use flapjack::index::partial_update::{PartialPatch, RecordPatches};

/// Add or update documents in batch
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/batch",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Batch operations or single document"),
    responses(
        (status = 200, description = "Documents added successfully", body = BatchWriteResponse),
        (status = 400, description = "Invalid request, record size or vectors"),
        (status = 413, description = "Batch exceeds configured operation limit"),
        (status = 409, description = "The earlier idempotent response is unavailable; the write is not re-executed"),
        (status = 403, description = "Invalid Application-ID or API key")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn add_documents(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedAppId(app_id)): Extension<AuthenticatedAppId>,
    Path(index_name): Path<String>,
    request_key: crate::auth::RequestKey,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Result<axum::response::Response, FlapjackError> {
    use crate::idempotency::{IdempotencyRecord, BATCH_INDEX_WILDCARD, IDEMPOTENCY_HEADER};

    validate_object_idempotency_targets(&index_name, &req, &request_key)?;

    let index_segment = if index_name == BATCH_INDEX_WILDCARD {
        BATCH_INDEX_WILDCARD
    } else {
        index_name.as_str()
    };

    let idem_key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(ref key) = idem_key {
        match state
            .idempotency_cache
            .lookup_scoped(&app_id, index_segment, key)
        {
            Ok(Some(record)) => {
                if index_segment == BATCH_INDEX_WILDCARD {
                    // This cache identity deliberately keeps the first reply,
                    // independent of the new body or key. Authorize that reply's
                    // real targets too; never re-execute an unauthorized replay.
                    match serde_json::from_slice::<AddDocumentsResponse>(&record.body) {
                        Ok(AddDocumentsResponse::MultiIndexAlgolia { task_id, .. }) => {
                            request_key.require_indexes(task_id.keys().map(String::as_str))?
                        }
                        Ok(
                            AddDocumentsResponse::Algolia { .. }
                            | AddDocumentsResponse::Legacy { .. },
                        ) => request_key.require_indexes([BATCH_INDEX_WILDCARD])?,
                        Err(_) => {
                            // The first write may have happened. Keep its entry;
                            // neither re-execute nor expose an unreadable reply.
                            return Ok(crate::error_response::json_error(
                                axum::http::StatusCode::CONFLICT,
                                "The earlier request's response is unavailable.",
                            ));
                        }
                    }
                }
                return Ok(record.into_response());
            }
            Ok(None) => {}
            Err(err) => {
                tracing::error!(error = %err, "idempotency cache lookup failed");
                return Err(FlapjackError::Io(
                    "idempotency persistence lookup failed".to_string(),
                ));
            }
        }
    }

    // Render write errors into the response rather than propagating them as `Err`.
    // With durable adds, run_add_documents now awaits the Tantivy commit, so a commit
    // failure (5xx) or ack timeout (503) must surface as a real error status — never a
    // false 200. The status is identical whether axum converts an `Err` or we return
    // the rendered response here; returning it directly also lets callers that invoke
    // the handler outside the router observe the mapped status (PL-13 contract).
    let response = match run_add_documents(&state, &index_name, req).await {
        Ok(response) => response,
        Err(err) => {
            // The wildcard route never certifies the whole request as refused,
            // including legacy bodies that bypass the grouped batch executor.
            let err = if index_name == BATCH_INDEX_WILDCARD {
                err.without_admission_certainty()
            } else {
                err
            };
            return Ok(err.into_response());
        }
    };

    if let Some(key) = idem_key {
        if let Ok(body_bytes) = serde_json::to_vec(&response) {
            if let Err(err) = state.idempotency_cache.store_scoped(
                &app_id,
                index_segment,
                &key,
                IdempotencyRecord::json(axum::http::StatusCode::OK, body_bytes.into()),
            ) {
                tracing::error!(
                    error = %err,
                    app_id = %app_id,
                    index_segment,
                    idempotency_key = %key,
                    "idempotency cache store failed after successful write; returning write response"
                );
            }
        }
    }

    Ok(Json(response).into_response())
}

fn validate_object_idempotency_targets(
    index_name: &str,
    request: &serde_json::Value,
    key: &crate::auth::RequestKey,
) -> Result<(), FlapjackError> {
    if index_name != crate::idempotency::BATCH_INDEX_WILDCARD {
        flapjack::validate_index_name(index_name)?;
        return key.require_indexes([index_name]);
    }

    if let Ok(AddDocumentsRequest::Batch { requests }) =
        serde_json::from_value::<AddDocumentsRequest>(request.clone())
    {
        for target in requests
            .iter()
            .filter_map(|operation| operation.index_name.as_deref())
        {
            flapjack::validate_index_name(target)?;
            key.require_indexes([target])?;
        }
    } else {
        // Non-batch fallback resolves against the literal path name. Do not
        // let the wildcard middleware exemption bypass that name's scope.
        key.require_indexes([index_name])?;
    }

    Ok(())
}

/// Failure outcome of the add-documents pipeline.
///
/// Distinguishes a request rejected before it was ever enqueued (no task exists)
/// from a write that was accepted into the queue but failed to commit durably. The
/// latter carries the enqueued `taskID` so the error response still reports it —
/// preserving the Algolia write-response contract (every accepted write has a
/// `taskID`) even when the durable commit fails or times out (PL-13 ack-on-durable).
pub(super) enum AddDocumentsError {
    /// Legacy failure without a task ID; some post-admission checks also use it.
    Rejected(FlapjackError),
    /// Proven before this group admitted any write.
    Refused(FlapjackError),
    HaRefused,
    /// Enqueued but the durable commit failed or timed out; reports the `taskID`.
    DurableCommitFailed {
        task_id: i64,
        source: Box<FlapjackError>,
        committed_task_ids: HashMap<String, i64>,
        later_refused: bool,
    },
}

impl From<FlapjackError> for AddDocumentsError {
    fn from(err: FlapjackError) -> Self {
        AddDocumentsError::Rejected(err)
    }
}

impl AddDocumentsError {
    /// A local refusal cannot certify a request whose earlier group committed.
    fn after_committed_prefix(
        self,
        last_committed_task_id: Option<i64>,
        committed_task_ids: &HashMap<String, i64>,
    ) -> Self {
        let Some(prefix_task_id) = last_committed_task_id else {
            return self;
        };
        let (task_id, source, later_refused) = match self {
            Self::DurableCommitFailed {
                task_id, source, ..
            } => (task_id, source, false),
            Self::Rejected(source) => (prefix_task_id, Box::new(source), false),
            Self::Refused(source) => (prefix_task_id, Box::new(source), true),
            Self::HaRefused => (
                prefix_task_id,
                Box::new(FlapjackError::HaOperationRefused),
                true,
            ),
        };
        Self::DurableCommitFailed {
            task_id,
            source,
            committed_task_ids: committed_task_ids.clone(),
            later_refused,
        }
    }

    // A multi-index request cannot certify that the whole request was refused,
    // even when the first group fails. Keep all other error semantics intact.
    fn without_admission_certainty(self) -> Self {
        match self {
            Self::Rejected(FlapjackError::WriteNotAdmitted(error))
            | Self::Refused(FlapjackError::WriteNotAdmitted(error)) => {
                Self::Rejected((*error).write_not_applied())
            }
            other => other,
        }
    }

    fn admission_failed(source: FlapjackError) -> Self {
        match source {
            FlapjackError::WriteNotApplied | FlapjackError::WriteNotAdmitted(_) => {
                Self::Refused(source)
            }
            other => Self::Rejected(other),
        }
    }

    fn durable_commit_failed(task_id: i64, source: FlapjackError) -> Self {
        AddDocumentsError::DurableCommitFailed {
            task_id,
            source: Box::new(source),
            committed_task_ids: HashMap::new(),
            later_refused: false,
        }
    }

    // Adds formerly rendered all non-timeout failures without a task ID.
    fn durable_add_failed(task_id: i64, source: FlapjackError) -> Self {
        if source.write_outcome_is_unknown() {
            Self::durable_commit_failed(task_id, source)
        } else {
            Self::Rejected(source)
        }
    }
}

impl axum::response::IntoResponse for AddDocumentsError {
    /// TODO: Document AddDocumentsError.into_response.
    fn into_response(self) -> axum::response::Response {
        match self {
            AddDocumentsError::Rejected(err) | AddDocumentsError::Refused(err) => {
                err.into_response()
            }
            AddDocumentsError::HaRefused => crate::ha_log::fixed_refusal().into_response(),
            AddDocumentsError::DurableCommitFailed {
                task_id,
                source,
                committed_task_ids,
                later_refused,
            } => {
                let partial = !committed_task_ids.is_empty();
                let ambiguous = partial || source.write_outcome_is_unknown();
                let status = if partial {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                } else {
                    source.status_code()
                };
                let message = if partial && later_refused {
                    format!("Earlier index groups committed; later group was refused: {}. Nothing of the refused group was admitted; inspect committedTaskIDs. Do not resend the whole batch.", source.api_message())
                } else if partial {
                    format!("Earlier index groups committed; later group returned: {}. Whole-batch outcome is unknown; inspect taskID and committedTaskIDs.", source.api_message())
                } else {
                    source.api_message()
                };
                let mut body = serde_json::json!({
                    "taskID": task_id,
                    "message": message,
                    "status": status.as_u16(),
                });
                if partial {
                    body["committedTaskIDs"] = serde_json::json!(committed_task_ids);
                }
                let mut response = (status, Json(body)).into_response();
                // Preserve existing pressure hints, but never invite a resend
                // when the admitted write may still finish.
                if !ambiguous
                    && (matches!(
                        source.as_ref(),
                        FlapjackError::TooManyConcurrentWrites { .. }
                            | FlapjackError::QueueFull
                            | FlapjackError::WriteNotApplied
                    ) || (matches!(source.as_ref(), FlapjackError::IndexPaused(_))
                        && std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1")))
                {
                    response
                        .headers_mut()
                        .insert("Retry-After", "1".parse().unwrap());
                }
                if ambiguous {
                    response
                        .headers_mut()
                        .insert("x-flapjack-write-ambiguous", "true".parse().unwrap());
                }
                response
            }
        }
    }
}

/// TODO: Document run_add_documents.
async fn run_add_documents(
    state: &Arc<AppState>,
    index_name: &str,
    req: serde_json::Value,
) -> Result<AddDocumentsResponse, AddDocumentsError> {
    check_not_paused(&state.paused_indexes, index_name)?;
    if index_name != "*" {
        reject_writes_to_virtual_replica(state, index_name)?;
    }
    if let Ok(batch_req) = serde_json::from_value::<AddDocumentsRequest>(req.clone()) {
        if index_name == "*" {
            return batch::add_documents_multi_index_impl(State(state.clone()), batch_req)
                .await
                .map(|json| json.0);
        }

        if let AddDocumentsRequest::Batch { requests } = &batch_req {
            if requests.iter().any(|op| op.index_name.is_some()) {
                return Err(FlapjackError::InvalidQuery(
                    "The indexName attribute is only allowed on multiple indexes".to_string(),
                )
                .into());
            }
        }

        return batch::add_documents_batch_impl(
            State(state.clone()),
            index_name.to_string(),
            batch_req,
        )
        .await
        .map(|json| json.0);
    }

    let doc_map = req
        .as_object()
        .ok_or_else(|| FlapjackError::InvalidQuery("Expected object".to_string()))?
        .clone();

    check_record_size(&doc_map)?;

    let id = Document::object_id_value(doc_map.get("objectID"))?
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| FlapjackError::InvalidQuery("Missing objectID".to_string()))?;

    #[cfg(feature = "vector-search")]
    validate_document_vectors(state, index_name, &req)?;

    let document = Document::from_body(id.clone(), doc_map);
    validate_geoloc_admission(|| document.id.clone(), document.fields.get("_geoloc"))?;
    crate::ha_log::admit_document_index(&state.manager, index_name)?;
    validate_prepared_document(state, index_name, &document, None)?;
    // Enqueue, then wait for the durable commit while still holding the task so a
    // commit failure can report the taskID (PL-13). QueueFull surfaces as a 429 with
    // no task id, matching the pre-enqueue backpressure contract.
    let task = state
        .manager
        .admit_ha_document_actions(
            index_name,
            vec![flapjack::index::write_queue::WriteAction::Upsert(
                document.clone(),
            )],
        )
        .await
        .map_err(AddDocumentsError::admission_failed)?;
    crate::retry_adoption::track(&task);
    if let Err(source) = state.manager.wait_for_write_durable(&task.id).await {
        return Err(AddDocumentsError::durable_commit_failed(
            task.numeric_id,
            source,
        ));
    }
    sync_add_documents_to_standard_replicas(state, index_name, &[document]).await?;

    Ok(AddDocumentsResponse::Algolia {
        task_id: task.numeric_id,
        object_ids: vec![id],
    })
}

pub(super) async fn add_documents_tracked(
    state: &Arc<AppState>,
    index: &str,
    docs: Vec<Document>,
) -> Result<TaskInfo, AddDocumentsError> {
    let task = state
        .manager
        .admit_documents_durable_wait(index, docs)
        .await
        .map_err(AddDocumentsError::admission_failed)?;
    crate::retry_adoption::track(&task);
    state
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .map_err(|source| AddDocumentsError::durable_add_failed(task.numeric_id, source))?;
    Ok(task)
}

/// Queue deletes and preserve the accepted-write task metadata on durable commit
/// failures so handlers can return Algolia-compatible error payloads.
/// A caller must have had no earlier effect when HA admission can certify a
/// refusal here. HA deleteByQuery has no standard replicas to delete first.
pub(super) async fn delete_documents_durable_task_aware(
    state: &Arc<AppState>,
    index_name: &str,
    object_ids: Vec<String>,
) -> Result<TaskInfo, AddDocumentsError> {
    crate::ha_log::admit_document_index(&state.manager, index_name)?;
    let task = state
        .manager
        .admit_ha_document_actions(
            index_name,
            object_ids
                .into_iter()
                .map(flapjack::index::write_queue::WriteAction::Delete)
                .collect(),
        )
        .await
        .map_err(AddDocumentsError::admission_failed)?;
    crate::retry_adoption::track(&task);
    if let Err(source) = state.manager.wait_for_write_durable(&task.id).await {
        return Err(AddDocumentsError::durable_commit_failed(
            task.numeric_id,
            source,
        ));
    }
    Ok(task)
}

/// Mirror accepted deletes to standard replicas while preserving the already
/// accepted primary taskID in any durable-failure response.
pub(super) async fn sync_delete_documents_to_standard_replicas_task_aware(
    state: &Arc<AppState>,
    primary_index_name: &str,
    object_ids: &[String],
    accepted_task_id: i64,
) -> Result<(), AddDocumentsError> {
    sync_delete_documents_to_standard_replicas(state, primary_index_name, object_ids)
        .await
        .map_err(|source| AddDocumentsError::durable_commit_failed(accepted_task_id, source))
}

/// Get a single object by ID
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/{objectID}",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Object ID to retrieve")
    ),
    responses(
        (status = 200, description = "Object retrieved successfully", body = serde_json::Value),
        (status = 404, description = "Object not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_object(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
    key: crate::auth::RequestKey,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, FlapjackError> {
    let restrictions = super::restrictions::ReadRestrictions::parse(&headers)?;
    if state.manager.ha_log().is_none() && is_virtual_settings_only_index(&state, &index_name) {
        return Err(FlapjackError::ObjectNotFound);
    }
    let mut keyed = crate::dto::SearchRequest::default();
    key.apply_to_record_read(&mut keyed)?;
    let doc = read_frontier::MissFrontiers::default()
        .get(&state, &index_name, &object_id, keyed.key_filter.as_ref())
        .await?;

    match doc {
        None => Err(FlapjackError::ObjectNotFound),
        Some(document) => {
            let privacy_settings = if restrictions.hide {
                super::restrictions::settings_for_read_async(&state, &index_name).await?
            } else {
                None
            };
            let mut obj = serde_json::Map::new();
            obj.insert(
                "objectID".to_string(),
                serde_json::Value::String(document.id),
            );

            for (key, value) in document.fields {
                if keyed
                    .attributes_to_retrieve
                    .as_ref()
                    .is_some_and(|attrs| !super::restrictions::retrieves(attrs, &key))
                {
                    continue;
                }
                obj.insert(key, field_value_to_json_value(&value));
            }

            let mut value = serde_json::Value::Object(obj);
            if let Some(settings) = privacy_settings {
                super::restrictions::hide_record(&mut value, &settings);
            }
            Ok(restrictions.acknowledge(Json(value), true, false))
        }
    }
}

/// Delete a record from the specified index by its object ID.
#[utoipa::path(
    delete,
    path = "/1/indexes/{indexName}/{objectID}",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Object ID to delete")
    ),
    responses(
        (status = 200, description = "Object deleted successfully", body = DeleteObjectResponse),
        (status = 404, description = "Object not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn delete_object(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
) -> Result<axum::response::Response, FlapjackError> {
    check_not_paused(&state.paused_indexes, &index_name)?;
    check_path_object_id(&object_id)?;
    reject_writes_to_virtual_replica(&state, &index_name)?;
    let delete_ids = vec![object_id];
    let pre_seq = state
        .manager
        .get_oplog(&index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);
    let delete_task =
        match delete_documents_durable_task_aware(&state, &index_name, delete_ids.clone()).await {
            Ok(task) => task,
            Err(err) => return Ok(err.into_response()),
        };
    if let Err(err) = sync_delete_documents_to_standard_replicas_task_aware(
        &state,
        &index_name,
        &delete_ids,
        delete_task.numeric_id,
    )
    .await
    {
        return Ok(err.into_response());
    }
    batch::trigger_replication(&state, &index_name, pre_seq, false);

    // Increment usage counter: 1 document deleted
    state
        .usage_counters
        .entry(index_name.clone())
        .or_insert_with(crate::usage_middleware::TenantUsageCounters::new)
        .documents_deleted_total
        .fetch_add(
            crate::retry_adoption::usage_delta(1),
            std::sync::atomic::Ordering::Relaxed,
        );

    // The write's own id: it has a client task row, so it reads `published`
    // after a restart. A fresh no-op id would not.
    let task = delete_task;
    Ok(Json(DeleteObjectResponse {
        task_id: task.numeric_id,
        deleted_at: chrono::Utc::now().to_rfc3339(),
    })
    .into_response())
}

/// Add or replace a record in the specified index.
#[utoipa::path(
    put,
    path = "/1/indexes/{indexName}/{objectID}",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Object ID to update or create")
    ),
    request_body(content = serde_json::Value, description = "Object data"),
    responses(
        (status = 200, description = "Object updated successfully", body = PutObjectResponse),
        (status = 400, description = "Invalid request")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn put_object(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
    Json(mut body): Json<serde_json::Map<String, serde_json::Value>>,
) -> Result<axum::response::Response, FlapjackError> {
    check_not_paused(&state.paused_indexes, &index_name)?;
    check_path_object_id(&object_id)?;
    reject_writes_to_virtual_replica(&state, &index_name)?;
    check_record_size(&body)?;

    body.remove("objectID");

    let document = Document::from_body(object_id.clone(), body);
    validate_geoloc_admission(|| document.id.clone(), document.fields.get("_geoloc"))?;
    crate::ha_log::admit_document_index(&state.manager, &index_name)?;
    state.manager.create_tenant_with_cause(
        &index_name,
        flapjack::index::manager::CreateCause::WriteTarget,
    )?;

    validate_prepared_document(&state, &index_name, &document, None)?;

    let pre_seq = state
        .manager
        .get_oplog(&index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);
    let task =
        if state.manager.ha_log().is_some() {
            // Upsert replaces the document itself. An explicit delete would expose
            // an absent value if a log-object cut separated it from this upsert.
            let task = state
                .manager
                .admit_ha_document_actions(
                    &index_name,
                    vec![flapjack::index::write_queue::WriteAction::Upsert(
                        document.clone(),
                    )],
                )
                .await?;
            crate::retry_adoption::track(&task);
            if let Err(source) = state.manager.wait_for_write_durable(&task.id).await {
                return Ok(
                    AddDocumentsError::durable_commit_failed(task.numeric_id, source)
                        .into_response(),
                );
            }
            task
        } else {
            let delete_ids = vec![object_id.clone()];
            let delete_task =
                match delete_documents_durable_task_aware(&state, &index_name, delete_ids.clone())
                    .await
                {
                    Ok(task) => task,
                    Err(err) => return Ok(err.into_response()),
                };
            if let Err(err) = sync_delete_documents_to_standard_replicas_task_aware(
                &state,
                &index_name,
                &delete_ids,
                delete_task.numeric_id,
            )
            .await
            {
                return Ok(err.into_response());
            }
            let task = state
                .manager
                .add_documents_durable(&index_name, vec![document.clone()])
                .await?;
            sync_add_documents_to_standard_replicas(&state, &index_name, &[document]).await?;
            task
        };
    batch::trigger_replication(&state, &index_name, pre_seq, false);

    // Increment usage counter: 1 document indexed (put = upsert)
    state
        .usage_counters
        .entry(index_name.clone())
        .or_insert_with(crate::usage_middleware::TenantUsageCounters::new)
        .documents_indexed_total
        .fetch_add(
            crate::retry_adoption::usage_delta(1),
            std::sync::atomic::Ordering::Relaxed,
        );

    Ok(Json(PutObjectResponse {
        task_id: task.numeric_id,
        object_id,
        updated_at: chrono::Utc::now().to_rfc3339(),
    })
    .into_response())
}

/// Reads one record as the request's key may see it. With a key filter the
/// record is looked up by ID through that filter in one query, with no rules
/// and no ranking (getObject never applies rules), so a record outside the
/// filter is absent, exactly as if it did not exist.
fn get_document_for_key(
    state: &AppState,
    index_name: &str,
    object_id: &str,
    key_filter: Option<&flapjack::types::Filter>,
) -> Result<Option<Document>, FlapjackError> {
    let Some(key_filter) = key_filter else {
        return state.manager.get_document(index_name, object_id);
    };
    Ok(state
        .manager
        .get_documents_matching_filter(index_name, &[object_id], key_filter)?
        .remove(object_id))
}

/// Get multiple objects by ID in batch
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/objects",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body = GetObjectsRequest,
    responses(
        (status = 200, description = "Objects retrieved successfully", body = GetObjectsResponse)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_objects(
    State(state): State<Arc<AppState>>,
    key: crate::auth::RequestKey,
    headers: axum::http::HeaderMap,
    Json(req): Json<GetObjectsRequest>,
) -> Result<axum::response::Response, FlapjackError> {
    let restrictions = super::restrictions::ReadRestrictions::parse(&headers)?;
    let mut keyed = crate::dto::SearchRequest::default();
    key.apply_to_record_read(&mut keyed)?;
    let mut results = Vec::new();
    // Validate every requested namespace before any local lookup or proof.
    if req
        .requests
        .iter()
        .any(|request| !key.allows_index(&request.index_name))
    {
        return Err(crate::auth::invalid_api_credentials_flapjack_error());
    }
    let reads =
        read_frontier::MissFrontiers::get_all(&state, &req.requests, keyed.key_filter.as_ref())
            .await?;
    for (request, read) in req.requests.into_iter().zip(reads) {
        match read {
            Ok(Some(document)) => {
                let privacy_settings = if restrictions.hide {
                    super::restrictions::settings_for_read_async(&state, &request.index_name)
                        .await?
                } else {
                    None
                };
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "objectID".to_string(),
                    serde_json::Value::String(document.id),
                );

                for (key, value) in document.fields {
                    // A list the key forces replaces the request's.
                    let attrs = keyed.attributes_to_retrieve.as_ref();
                    if let Some(attrs) = attrs.or(request.attributes_to_retrieve.as_ref()) {
                        if !super::restrictions::retrieves(attrs, &key) {
                            continue;
                        }
                    }
                    obj.insert(key, field_value_to_json_value(&value));
                }

                let mut value = serde_json::Value::Object(obj);
                if let Some(settings) = privacy_settings {
                    super::restrictions::hide_record(&mut value, &settings);
                }
                results.push(value);
            }
            Ok(None) => {
                results.push(serde_json::Value::Null);
            }
            Err(error @ FlapjackError::IndexPaused(_)) if state.manager.ha_log().is_some() => {
                return Err(error);
            }
            Err(_) => {
                results.push(serde_json::Value::Null);
            }
        }
        #[cfg(test)]
        super::read_frontier_tests::at(&state, &request.object_id, 0).await;
    }

    Ok(restrictions.acknowledge(Json(GetObjectsResponse { results }), true, false))
}

#[cfg(feature = "fault-injection")]
async fn delete_by_query_admission_checkpoint() -> Result<(), FlapjackError> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_DELETE_BY_QUERY_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(path.with_extension("reached"), b"admitted")?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    while !path.with_extension("release").exists() {
        if tokio::time::Instant::now() >= deadline {
            return Err(FlapjackError::Io(
                "delete-by-query admission checkpoint was not released".into(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    Ok(())
}

/// Delete objects matching a filter query
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/deleteByQuery",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body = DeleteByQueryRequest,
    responses(
        (status = 200, description = "Objects deleted successfully", body = serde_json::Value),
        (status = 400, description = "Invalid filter query")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn delete_by_query(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
    payload: Result<Json<DeleteByQueryRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::response::Response, FlapjackError> {
    let Json(req) = payload.map_err(|e| FlapjackError::InvalidQuery(e.body_text()))?;
    if let Some(name) = req.unsupported.keys().next() {
        return Err(FlapjackError::InvalidQuery(format!(
            "Unsupported deleteByQuery field {name}"
        )));
    }
    check_not_paused(&state.paused_indexes, &index_name)?;
    crate::ha_log::admit_document_index(&state.manager, &index_name)?;
    reject_writes_to_virtual_replica(&state, &index_name)?;
    let exact = crate::dto::SearchRequest {
        filters: req.filters,
        facet_filters: req.facet_filters,
        numeric_filters: req.numeric_filters,
        tag_filters: req.tag_filters,
        ..Default::default()
    };
    let Some((filter, filter_str)) = exact.build_exact_filter()? else {
        return Err(FlapjackError::InvalidQuery(
            "A nonempty delete restriction is required".into(),
        ));
    };

    // Validate against the current schema/settings before allocating any task.
    // The ordered worker keeps its own compilation after preceding writes drain.
    let index = state.manager.get_or_load(&index_name)?;
    let settings = state.manager.try_get_settings(&index_name)?;
    let _ = flapjack::query::FilterCompiler::new(index.inner().schema())
        .compile_exact(&filter, settings.as_deref())?;

    let max_matches = state
        .manager
        .ha_log()
        .map(|log| log.delete_by_query_max_matches());
    if state
        .manager
        .ha_log()
        .is_some_and(|log| log.config.pipeline_enabled())
    {
        #[cfg(feature = "fault-injection")]
        delete_by_query_admission_checkpoint().await?;
        // Recheck immediately before enqueueing: a refusal after the earlier
        // filter preflight still certifies that this request created no task.
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        let task = state
            .manager
            .admit_ha_document_actions(
                &index_name,
                vec![flapjack::index::write_queue::WriteAction::DeleteByQuery {
                    filter: filter_str,
                    max_matches: max_matches.expect("HA configured above"),
                }],
            )
            .await?;
        crate::retry_adoption::track(&task);
        if let Err(error) = state.manager.wait_for_write_durable(&task.id).await {
            if matches!(error, FlapjackError::HaOperationRefused) {
                return Ok(crate::ha_log::fixed_refusal().into_response());
            }
            // Task storage retains rendered failures. Preserve the filter's
            // pre-append validation status rather than returning a commit500.
            if let Ok(task) = state.manager.get_task(&task.id) {
                if let flapjack::types::TaskStatus::Failed(message) = task.status {
                    if let Some(message) = message.strip_prefix("Invalid query: ") {
                        return Err(FlapjackError::InvalidQuery(message.to_owned()));
                    }
                }
            }
            return Ok(
                AddDocumentsError::durable_commit_failed(task.numeric_id, error).into_response(),
            );
        }
        let completed = state.manager.get_task(&task.id)?;
        state
            .usage_counters
            .entry(index_name)
            .or_default()
            .documents_deleted_total
            .fetch_add(
                crate::retry_adoption::usage_delta(completed.received_documents as u64),
                std::sync::atomic::Ordering::Relaxed,
            );
        return Ok(Json(serde_json::json!({"taskID": task.numeric_id,
            "updatedAt": chrono::Utc::now().to_rfc3339()}))
        .into_response());
    }
    // Every match of one reader snapshot, never a search total. The deletes
    // are logged by objectID, so an HA follower replays the same set.
    let Some(all_ids) = state
        .manager
        .matching_object_ids(&index_name, &filter, max_matches)?
    else {
        return Ok(crate::ha_log::fixed_refusal().into_response());
    };

    if all_ids.is_empty() {
        let task = state.manager.make_noop_task_durable(&index_name).await?;
        return Ok(Json(serde_json::json!({
            "taskID": task.numeric_id,
            "updatedAt": chrono::Utc::now().to_rfc3339()
        }))
        .into_response());
    }

    let deleted_count = all_ids.len() as u64;
    let pre_seq = state
        .manager
        .get_oplog(&index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);
    #[cfg(feature = "fault-injection")]
    delete_by_query_admission_checkpoint().await?;
    // Replicas first: the primary keeps the matching records until every
    // replica has deleted them, so a repeat's search on the primary still
    // finds what a replica may hold.
    sync_delete_documents_to_standard_replicas(&state, &index_name, &all_ids).await?;
    let delete_task =
        match delete_documents_durable_task_aware(&state, &index_name, all_ids.clone()).await {
            Ok(task) => task,
            Err(err) => return Ok(err.into_response()),
        };
    batch::trigger_replication(&state, &index_name, pre_seq, false);

    // Increment usage counter: N documents deleted by query
    state
        .usage_counters
        .entry(index_name.clone())
        .or_insert_with(crate::usage_middleware::TenantUsageCounters::new)
        .documents_deleted_total
        .fetch_add(
            crate::retry_adoption::usage_delta(deleted_count),
            std::sync::atomic::Ordering::Relaxed,
        );

    let task = delete_task;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    }))
    .into_response())
}

/// Add a record to the specified index with an auto-generated object ID.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Object data (objectID is auto-generated)"),
    responses(
        (status = 201, description = "Object created successfully", body = SaveObjectResponse),
        (status = 400, description = "Record size or vectors are invalid")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn add_record_auto_id(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedAppId(app_id)): Extension<AuthenticatedAppId>,
    Path(index_name): Path<String>,
    headers: axum::http::HeaderMap,
    Json(mut body): Json<serde_json::Map<String, serde_json::Value>>,
) -> Result<axum::response::Response, FlapjackError> {
    use crate::idempotency::{IdempotencyRecord, IDEMPOTENCY_HEADER};

    flapjack::validate_index_name(&index_name)?;

    // A cached old response cannot bypass this identity's retirement fence.
    if state.manager.ha_log().is_some() {
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
    }

    let idem_key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if let Some(ref key) = idem_key {
        match state
            .idempotency_cache
            .lookup_scoped(&app_id, &index_name, key)
        {
            Ok(Some(record)) => return Ok(record.into_response()),
            Ok(None) => {}
            Err(err) => {
                tracing::error!(error = %err, "idempotency cache lookup failed");
                return Err(FlapjackError::Io(
                    "idempotency persistence lookup failed".to_string(),
                ));
            }
        }
    }

    check_not_paused(&state.paused_indexes, &index_name)?;
    reject_writes_to_virtual_replica(&state, &index_name)?;
    check_record_size(&body)?;

    let explicit_id =
        Document::object_id_value(body.get("objectID"))?.map(std::borrow::Cow::into_owned);
    body.remove("objectID");

    // Preserve the supplied ID; content hashing keeps ID-less retries safe.
    let generated_id = explicit_id.unwrap_or_else(|| auto_id_from_body(body.iter()));

    let document = Document::from_body(generated_id.clone(), body);
    validate_geoloc_admission(|| document.id.clone(), document.fields.get("_geoloc"))?;
    crate::ha_log::admit_document_index(&state.manager, &index_name)?;
    state.manager.create_tenant_with_cause(
        &index_name,
        flapjack::index::manager::CreateCause::WriteTarget,
    )?;

    validate_prepared_document(&state, &index_name, &document, None)?;
    let pre_seq = state
        .manager
        .get_oplog(&index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);
    let task = match add_documents_tracked(&state, &index_name, vec![document.clone()]).await {
        Ok(task) => task,
        Err(error) => return Ok(error.into_response()),
    };
    sync_add_documents_to_standard_replicas(&state, &index_name, &[document]).await?;
    batch::trigger_replication(&state, &index_name, pre_seq, true);

    // Increment usage counter: 1 document indexed (auto-id create)
    state
        .usage_counters
        .entry(index_name.clone())
        .or_insert_with(crate::usage_middleware::TenantUsageCounters::new)
        .documents_indexed_total
        .fetch_add(
            crate::retry_adoption::usage_delta(1),
            std::sync::atomic::Ordering::Relaxed,
        );

    let payload = SaveObjectResponse {
        task_id: task.numeric_id,
        object_id: generated_id,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    let status = axum::http::StatusCode::CREATED;

    if let Some(key) = idem_key {
        let body_bytes = serde_json::to_vec(&payload).unwrap_or_default();
        if let Err(err) = state.idempotency_cache.store_scoped(
            &app_id,
            &index_name,
            &key,
            IdempotencyRecord::json(status, body_bytes.into()),
        ) {
            tracing::error!(
                error = %err,
                app_id = %app_id,
                index_name = %index_name,
                idempotency_key = %key,
                "idempotency cache store failed after successful write; returning write response"
            );
        }
    }

    Ok((status, Json(payload)).into_response())
}

/// Partially update a record in the specified index by merging fields.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/{objectID}/partial",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Object ID to partially update"),
        ("createIfNotExists" = Option<bool>, Query, description = "Create the record if it doesn't exist (default: true)")
    ),
    request_body(content = serde_json::Value, description = "Fields to update"),
    responses(
        (status = 200, description = "Object partially updated", body = PartialUpdateObjectResponse),
        (status = 400, description = "Merged record size or vectors are invalid")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn partial_update_object(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
    Query(params): Query<PartialUpdateParams>,
    Json(body): Json<serde_json::Map<String, serde_json::Value>>,
) -> Result<axum::response::Response, FlapjackError> {
    check_not_paused(&state.paused_indexes, &index_name)?;
    check_path_object_id(&object_id)?;
    reject_writes_to_virtual_replica(&state, &index_name)?;
    validate_geo_patch(|| object_id.clone(), body.get("_geoloc"))?;
    crate::ha_log::admit_document_index(&state.manager, &index_name)?;
    state.manager.create_tenant_with_cause(
        &index_name,
        flapjack::index::manager::CreateCause::WriteTarget,
    )?;

    // The index's write thread merges the patch onto the newest state of the
    // record, so two overlapping patches both apply; this handler reads
    // nothing. An absent record with creation off is ignored (200, no row).
    let record = RecordPatches::new(
        object_id.clone(),
        vec![PartialPatch {
            body,
            create_if_not_exists: params.create_if_not_exists.unwrap_or(true),
            position: None,
        }],
    );
    let merged = record.merged.clone();
    let pre_seq = state
        .manager
        .get_oplog(&index_name)
        .map(|ol| ol.current_seq())
        .unwrap_or(0);
    let task = (state.manager)
        .apply_document_changes_wait(&index_name, Vec::new(), Vec::new(), vec![record])
        .await?;
    crate::retry_adoption::track(&task);
    if let Err(source) = state.manager.wait_for_write_durable(&task.id).await {
        return Ok(patch_task_error(task.numeric_id, source).into_response());
    }
    if let Some(document) = merged.take() {
        sync_add_documents_to_standard_replicas(&state, &index_name, &[document]).await?;
    }
    batch::trigger_replication(&state, &index_name, pre_seq, false);
    Ok(Json(PartialUpdateObjectResponse {
        task_id: task.numeric_id,
        object_id,
        updated_at: chrono::Utc::now().to_rfc3339(),
    })
    .into_response())
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialUpdateParams {
    pub create_if_not_exists: Option<bool>,
}

pub(crate) fn retry_task_error(
    task: i64,
    error: FlapjackError,
    reject_records: bool,
) -> axum::response::Response {
    if reject_records {
        patch_task_error(task, error).into_response()
    } else {
        AddDocumentsError::durable_commit_failed(task, error).into_response()
    }
}

/// A URL objectID follows the body objectID rule; the router passes an empty
/// path segment (`/1/indexes/i//partial`) through as "".
fn check_path_object_id(object_id: &str) -> Result<(), FlapjackError> {
    Document::object_id_value(Some(&serde_json::Value::String(object_id.to_owned())))?;
    Ok(())
}

#[cfg(test)]
#[path = "../objects_tests.rs"]
pub(crate) mod tests;
