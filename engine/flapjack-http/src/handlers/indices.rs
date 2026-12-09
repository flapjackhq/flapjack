//! Stub summary for engine/flapjack-http/src/handlers/indices.rs.
use axum::{
    extract::{Path, Query, State},
    Json,
};
use std::collections::HashMap;
use std::sync::Arc;

use super::replicas::{
    clear_removed_replica_primary_links, has_physical_index_data, reject_writes_to_virtual_replica,
    standard_replicas_for_primary,
};
use super::AppState;
use crate::dto::{CreateIndexRequest, CreateIndexResponse, DeleteIndexResponse};
use crate::security_audit::{emit_admin_action, Action, Actor, AuditIndexName, Outcome, Target};
use flapjack::error::FlapjackError;

/// Recursively compute total size of all files in a directory.
fn dir_size(path: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else if ft.is_dir() {
                total += dir_size(&entry.path());
            }
        }
    }
    total
}

/// Append an operation to the index oplog and asynchronously replicate new entries to followers.
///
/// Verify the exact appended row under the append receipt's lifecycle/finalization guards,
/// including when peer replication is disabled. Network delivery remains best-effort.
async fn replicate_oplog_entry(
    state: &AppState,
    index_name: &str,
    op_type: &str,
    payload: serde_json::Value,
) -> Result<(), FlapjackError> {
    let mut appended = state
        .manager
        .append_oplog(index_name, op_type, payload)
        .await?;
    let entry = appended.read_entry()?;
    drop(appended);

    replicate_verified_oplog_entry(state, index_name, entry);
    Ok(())
}

/// Copy logs its row in the source's log and move in the destination's; either
/// index may not exist (a copy or move from a missing source). The append
/// itself reports that as the missing-index error, which means there is no log
/// to write and no row to replicate. Skipping it keeps the operation's answer
/// and never creates a folder for a name that has no index.
async fn replicate_index_operation_oplog_entry(
    state: &AppState,
    index_name: &str,
    op_type: &str,
    payload: serde_json::Value,
) -> Result<(), FlapjackError> {
    match replicate_oplog_entry(state, index_name, op_type, payload).await {
        Err(FlapjackError::TenantNotFound(_)) => Ok(()),
        result => result,
    }
}

fn replicate_verified_oplog_entry(
    state: &AppState,
    index_name: &str,
    entry: flapjack::index::oplog::OpLogEntry,
) {
    let Some(repl_mgr) = state.replication_manager.as_ref().map(Arc::clone) else {
        return;
    };
    let ops = vec![entry];
    let mutation_permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok());
    let Some(mutation_permit) = mutation_permit else {
        tracing::warn!("[REPL] no admitted mutation permit for index replication child");
        return;
    };
    let tenant = index_name.to_string();
    tokio::spawn(async move {
        let _mutation_permit = mutation_permit;
        repl_mgr.replicate_ops(&tenant, ops).await;
    });
}

fn read_optional_json_file(path: &std::path::Path) -> serde_json::Value {
    match std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    {
        Some(value) => value,
        None => serde_json::Value::Null,
    }
}

/// Single index entry returned by the list-indices endpoint.
///
/// Field names are serialized in camelCase to match the Algolia REST API wire format.
/// `replicas`, `primary`, and `virtual_replica` are omitted from the response when `None`.
#[derive(Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ListIndexItem {
    pub name: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    pub entries: u64,
    #[serde(rename = "dataSize")]
    pub data_size: u64,
    #[serde(rename = "fileSize")]
    pub file_size: u64,
    #[serde(rename = "lastBuildTimeS")]
    pub last_build_time_s: u64,
    #[serde(rename = "numberOfPendingTasks")]
    pub number_of_pending_tasks: usize,
    #[serde(rename = "pendingTask")]
    pub pending_task: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replicas: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(rename = "virtual", skip_serializing_if = "Option::is_none")]
    pub virtual_replica: Option<bool>,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ListIndicesResponse {
    pub items: Vec<ListIndexItem>,
    #[serde(rename = "nbPages")]
    pub nb_pages: u64,
}

/// Create a new index
#[utoipa::path(
    post,
    path = "/1/indexes",
    tag = "indices",
    request_body = CreateIndexRequest,
    responses(
        (status = 200, description = "Index created successfully", body = CreateIndexResponse),
        (status = 400, description = "Invalid request"),
        (status = 409, description = "Index already exists"),
        (status = 403, description = "Invalid Application-ID or API key")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn create_index(
    State(state): State<Arc<AppState>>,
    key: crate::auth::RequestKey,
    Json(req): Json<CreateIndexRequest>,
) -> Result<Json<CreateIndexResponse>, FlapjackError> {
    key.require_indexes([req.uid.as_str()])?;
    state.manager.create_tenant(&req.uid)?;

    Ok(Json(CreateIndexResponse {
        uid: req.uid,
        created_at: chrono::Utc::now().to_rfc3339(),
    }))
}

/// Delete an index
#[utoipa::path(
    delete,
    path = "/1/indexes/{indexName}",
    tag = "indices",
    params(
        ("indexName" = String, Path, description = "Index name to delete")
    ),
    responses(
        (status = 200, description = "Index deleted successfully", body = DeleteIndexResponse),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn delete_index(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
) -> Result<Json<DeleteIndexResponse>, FlapjackError> {
    // Serialize deletion with queued topology changes. Read the replica list
    // inside that owner, after any earlier population has published its links.
    let worker = state.clone();
    let index = index_name.clone();
    let (completed, completion) = tokio::sync::oneshot::channel();
    let task = state
        .manager
        .enqueue_index_operation(&index_name, async move {
            let result = async {
                let replicas = standard_replicas_for_primary(&worker, &index)?;
                worker.manager.delete_tenant_for_request(&index).await?;
                clear_removed_replica_primary_links(&worker, &index, Some(&replicas), &[])
            }
            .await;
            let error = result.as_ref().err().map(ToString::to_string);
            let _ = completed.send(result);
            error.map_or(Ok(()), |error| Err(FlapjackError::Io(error)))
        })?;
    let result = completion
        .await
        .map_err(|_| FlapjackError::Io("index deletion worker stopped".into()))?;
    match result {
        Ok(()) => {
            let audit_index_name = AuditIndexName::from_validated(&index_name);
            emit_admin_action(
                Actor::admin_api_key(),
                Action::DeleteIndex,
                Target::index(&audit_index_name),
                Outcome::Success,
                None,
            );
        }
        Err(error) => {
            if let Ok(audit_index_name) = AuditIndexName::new(&index_name) {
                emit_admin_action(
                    Actor::admin_api_key(),
                    Action::DeleteIndex,
                    Target::index(&audit_index_name),
                    Outcome::Failure,
                    None,
                );
            }
            return Err(error);
        }
    }
    Ok(Json(DeleteIndexResponse {
        task_id: task.numeric_id,
        deleted_at: chrono::Utc::now().to_rfc3339(),
    }))
}

/// List all indices
#[utoipa::path(
    get,
    path = "/1/indexes",
    tag = "indices",
    params(
        ("page" = Option<i64>, Query, description = "Page number (null = return all unpaginated)"),
        ("hitsPerPage" = Option<i64>, Query, description = "Number of indices per page (default 100, max 1000)")
    ),
    responses(
        (status = 200, description = "List of all indices", body = ListIndicesResponse),
        (status = 400, description = "Invalid pagination parameters")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn list_indices(
    State(state): State<Arc<AppState>>,
    key: crate::auth::RequestKey,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<ListIndicesResponse>, FlapjackError> {
    let (page, hits_per_page) = parse_pagination_params(&params)?;

    let mut items: Vec<ListIndexItem> = Vec::new();

    for name in crate::tenant_dirs::valid_index_tenant_dir_names(&state.manager.base_path)? {
        if !key.allows_index(&name) {
            continue;
        }
        let index_path = state.manager.base_path.join(&name);
        let file_size = dir_size(&index_path);

        let settings = state.manager.get_settings(&name);
        let replicas = settings.as_ref().and_then(|s| s.replicas.clone());
        let primary = settings.as_ref().and_then(|s| s.primary.clone());
        let ha_view = state.manager.ha_log().is_some()
            && matches!(state.manager.ha_replica_primary(&name), Ok(Some(_)));
        let is_virtual = !ha_view && primary.is_some() && !has_physical_index_data(&state, &name);

        // Compute entries and dataSize together from the same searcher.
        // dataSize: Algolia defines this as "bytes in minified format" (logical data).
        // We approximate using Tantivy's store data_usage (compressed stored-document bytes).
        let (entries, data_size) = if is_virtual {
            (0, 0)
        } else {
            match state.manager.get_or_load(&name) {
                Ok(index) => {
                    let reader = index.reader();
                    let searcher = reader.searcher();
                    let entries = searcher.num_docs();
                    let data_size = searcher
                        .space_usage()
                        .map(|su| {
                            su.segments()
                                .iter()
                                .map(|seg| seg.store().data_usage().get_bytes())
                                .sum::<u64>()
                        })
                        .unwrap_or(file_size);
                    (entries, data_size)
                }
                Err(e) => {
                    tracing::warn!("Failed to load index {}: {}", name, e);
                    continue;
                }
            }
        };

        // Read durable metadata for createdAt and lastBuildTimeS
        let meta = state.manager.tenant_metadata(&name);

        // Algolia: createdAt is "" when index has no records
        let created_at = if entries == 0 {
            "".to_string()
        } else {
            meta.as_ref()
                .map(|m| m.created_at.clone())
                .unwrap_or_default()
        };

        let last_build_time_s = meta.as_ref().map(|m| m.last_build_time_s).unwrap_or(0);

        let pending = state.manager.pending_task_count(&name);

        items.push(ListIndexItem {
            name,
            created_at,
            updated_at: chrono::Utc::now().to_rfc3339(),
            entries,
            data_size,
            file_size,
            last_build_time_s,
            number_of_pending_tasks: pending,
            pending_task: pending > 0,
            replicas,
            primary,
            virtual_replica: if is_virtual { Some(true) } else { None },
        });
    }

    // Sort alphabetically by name for stable ordering
    items.sort_by(|a, b| a.name.cmp(&b.name));

    // Apply pagination
    let (paginated_items, nb_pages) = if let Some(p) = page {
        let hpp = hits_per_page.unwrap_or(100) as usize;
        let total = items.len();
        let nb_pages = if total == 0 { 1 } else { total.div_ceil(hpp) };
        let start = (p as usize) * hpp;
        let page_items = if start >= total {
            vec![]
        } else {
            items[start..(start + hpp).min(total)].to_vec()
        };
        (page_items, nb_pages as u64)
    } else {
        // No page param: return all items unpaginated
        (items, 1)
    };

    Ok(Json(ListIndicesResponse {
        items: paginated_items,
        nb_pages,
    }))
}

/// Extract and validate `page` and `hitsPerPage` query parameters from a string map.
///
/// # Returns
///
/// A tuple of `(page, hits_per_page)` where either value is `None` when the corresponding
/// key is absent from the map.
///
/// # Errors
///
/// Returns `InvalidQuery` if `page` is negative, `hitsPerPage` is less than 1 or greater
/// than 1000, or either value cannot be parsed as an `i64`.
fn parse_pagination_params(
    params: &HashMap<String, String>,
) -> Result<(Option<i64>, Option<i64>), FlapjackError> {
    let page: Option<i64> = params
        .get("page")
        .map(|v| {
            v.parse::<i64>()
                .map_err(|_| FlapjackError::InvalidQuery(format!("Invalid page value: {}", v)))
        })
        .transpose()?;

    let hits_per_page: Option<i64> = params
        .get("hitsPerPage")
        .map(|v| {
            v.parse::<i64>().map_err(|_| {
                FlapjackError::InvalidQuery(format!("Invalid hitsPerPage value: {}", v))
            })
        })
        .transpose()?;

    if let Some(p) = page {
        if p < 0 {
            return Err(FlapjackError::InvalidQuery("page must be >= 0".to_string()));
        }
    }

    if let Some(hpp) = hits_per_page {
        if hpp < 1 {
            return Err(FlapjackError::InvalidQuery(
                "hitsPerPage must be >= 1".to_string(),
            ));
        }
        if hpp > 1000 {
            return Err(FlapjackError::InvalidQuery(
                "hitsPerPage must be <= 1000".to_string(),
            ));
        }
    }

    Ok((page, hits_per_page))
}

/// Clear all documents from an index
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/clear",
    tag = "indices",
    params(
        ("indexName" = String, Path, description = "Index name to clear")
    ),
    responses(
        (status = 200, description = "Index cleared successfully", body = serde_json::Value),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn clear_index(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    let task_id = clear_index_impl(&state, &index_name).await?;
    Ok(Json(serde_json::json!({
        "taskID": task_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

/// Clear all documents from an index and its standard replicas, recording the operation in the oplog.
///
/// Rejects writes to virtual replicas, preserves index-level configuration and resources
/// for each cleared index, and returns the task ID of the resulting no-op task.
///
/// # Errors
///
/// Returns an error if the index is a virtual replica, if replica resolution fails,
/// or if any underlying clear operation fails.
pub(crate) async fn clear_index_impl(
    state: &Arc<AppState>,
    index_name: &String,
) -> Result<i64, FlapjackError> {
    if state.manager.ha_log().is_some() {
        crate::ha_log::admit_document_index(&state.manager, index_name)?;
        let task = state
            .manager
            .enqueue_ha_metadata(
                index_name,
                "clear_index",
                serde_json::json!({"index_name":index_name}),
                None,
            )
            .await?;
        state.manager.wait_for_write_durable(&task.id).await?;
        return Ok(task.numeric_id);
    }
    reject_writes_to_virtual_replica(state, index_name)?;
    let replica_names = standard_replicas_for_primary(state, index_name)?;

    // Only the path's index is the request's target; its standard replicas
    // are cleared (and created) as today. Record the primary's clear before
    // touching replicas: followers replay this row, so a replica clear that
    // fails must not leave the primary cleared here while followers keep its
    // old records. The clear, its row and the replica clears run as one
    // spawned unit, so a client that disconnects (dropping this handler)
    // cannot split them either; the unit logs its own failure, which nobody
    // may be waiting for. A crash, or a shutdown, before the unit ends can
    // still split them. The unit keeps the request's mutation permit, so a
    // release fence still waits for it after the handler is gone.
    let unit = {
        let (state, index_name) = (Arc::clone(state), index_name.clone());
        let permit = crate::pause_registry::request_mutation_permit();
        let unit = async move {
            let result = async {
                clear_single_index_preserving_settings(
                    &state,
                    &index_name,
                    flapjack::index::manager::CreateCause::WriteTarget,
                )
                .await
                .map_err(|error| ("clear the index".to_string(), error))?;
                replicate_oplog_entry(
                    &state,
                    &index_name,
                    "clear_index",
                    serde_json::json!({ "index_name": index_name }),
                )
                .await
                .map_err(|error| ("record the clear row".to_string(), error))?;
                for replica_name in replica_names {
                    clear_single_index_preserving_settings(
                        &state,
                        &replica_name,
                        flapjack::index::manager::CreateCause::Other,
                    )
                    .await
                    .map_err(|error| (format!("clear replica {replica_name}"), error))?;
                }
                Ok::<(), (String, FlapjackError)>(())
            }
            .await;
            result.map_err(|(step, error)| {
                tracing::error!(index = %index_name, step = %step, %error, "clear did not finish");
                error
            })
        };
        tokio::spawn(async move {
            match permit {
                Some(permit) => crate::pause_registry::scope_request_mutation(permit, unit).await,
                None => unit.await,
            }
        })
    };
    unit.await
        .map_err(|error| FlapjackError::Tantivy(format!("clear task: {error}")))??;

    let task = state.manager.make_noop_task(index_name)?;
    Ok(task.numeric_id)
}

/// Clear record data through the manager, retaining every index resource.
async fn clear_single_index_preserving_settings(
    state: &Arc<AppState>,
    index_name: &str,
    cause: flapjack::index::manager::CreateCause,
) -> Result<(), FlapjackError> {
    state
        .manager
        .clear_index_documents_with_cause(index_name, cause)
        .await
}

/// Compact an index (merge segments and reclaim disk space)
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/compact",
    tag = "indices",
    params(
        ("indexName" = String, Path, description = "Index name to compact")
    ),
    responses(
        (status = 200, description = "Compaction started", body = serde_json::Value),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn compact_index(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    let task = state.manager.compact_index(&index_name)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{body_json, TestStateBuilder};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use std::collections::HashMap;
    use tower::ServiceExt;

    #[test]
    fn dir_size_nonexistent() {
        assert_eq!(dir_size(std::path::Path::new("/nonexistent/path")), 0);
    }

    #[test]
    fn dir_size_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(dir_size(dir.path()), 0);
    }

    #[test]
    fn dir_size_with_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap(); // 5 bytes
        std::fs::write(dir.path().join("b.txt"), "world!").unwrap(); // 6 bytes
        assert_eq!(dir_size(dir.path()), 11);
    }

    #[test]
    fn dir_size_recursive() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("top.txt"), "ab").unwrap(); // 2 bytes
        std::fs::write(sub.join("nested.txt"), "cde").unwrap(); // 3 bytes
        assert_eq!(dir_size(dir.path()), 5);
    }

    #[test]
    fn parse_pagination_rejects_negative_page() {
        let mut params = HashMap::new();
        params.insert("page".to_string(), "-1".to_string());

        let err = parse_pagination_params(&params).unwrap_err();
        assert!(matches!(err, FlapjackError::InvalidQuery(_)));
        assert!(err.to_string().contains("page must be >= 0"));
    }

    #[test]
    fn parse_pagination_rejects_zero_hits_per_page() {
        let mut params = HashMap::new();
        params.insert("hitsPerPage".to_string(), "0".to_string());

        let err = parse_pagination_params(&params).unwrap_err();
        assert!(matches!(err, FlapjackError::InvalidQuery(_)));
        assert!(err.to_string().contains("hitsPerPage must be >= 1"));
    }

    #[test]
    fn parse_pagination_rejects_hits_per_page_above_max() {
        let mut params = HashMap::new();
        params.insert("hitsPerPage".to_string(), "1001".to_string());

        let err = parse_pagination_params(&params).unwrap_err();
        assert!(matches!(err, FlapjackError::InvalidQuery(_)));
        assert!(err.to_string().contains("hitsPerPage must be <= 1000"));
    }

    #[test]
    fn parse_pagination_accepts_valid_values() {
        let mut params = HashMap::new();
        params.insert("page".to_string(), "2".to_string());
        params.insert("hitsPerPage".to_string(), "50".to_string());

        let (page, hits_per_page) = parse_pagination_params(&params).unwrap();
        assert_eq!(page, Some(2));
        assert_eq!(hits_per_page, Some(50));
    }

    #[test]
    fn parse_pagination_accepts_absent_values() {
        let params = HashMap::new();
        let (page, hits_per_page) = parse_pagination_params(&params).unwrap();
        assert_eq!(page, None);
        assert_eq!(hits_per_page, None);
    }

    // ── Stage 5: Wire-Format Parity ────────────────────────────────────────────

    /// list_indices returns dataSize and fileSize as integer byte values,
    /// with dataSize <= fileSize (dataSize is stored-document bytes,
    /// fileSize is total directory size including overhead).
    #[tokio::test]
    async fn list_indices_reports_datasize_filesize_byte_semantics() {
        let tmp = tempfile::tempdir().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();

        // Create a test index with documents
        state.manager.create_tenant("test_size_idx").unwrap();
        let settings = flapjack::index::settings::IndexSettings {
            searchable_attributes: Some(vec!["title".to_string()]),
            ..Default::default()
        };
        let settings_path = tmp.path().join("test_size_idx").join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, serde_json::to_string(&settings).unwrap()).unwrap();

        // Add some documents to create actual data
        state
            .manager
            .add_documents_sync(
                "test_size_idx",
                vec![
                    flapjack::Document {
                        id: "doc1".into(),
                        fields: {
                            let mut m = std::collections::HashMap::new();
                            m.insert(
                                "title".into(),
                                flapjack::FieldValue::Text(
                                    "hello world this is a test document".into(),
                                ),
                            );
                            m
                        },
                    },
                    flapjack::Document {
                        id: "doc2".into(),
                        fields: {
                            let mut m = std::collections::HashMap::new();
                            m.insert(
                                "title".into(),
                                flapjack::FieldValue::Text(
                                    "another test document for sizing".into(),
                                ),
                            );
                            m
                        },
                    },
                ],
            )
            .await
            .unwrap();

        let app = Router::new()
            .route("/1/indexes", get(list_indices))
            .with_state(Arc::clone(&state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/1/indexes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;

        let items = body["items"]
            .as_array()
            .expect("list_indices response must contain items array");
        let index_item = items
            .iter()
            .find(|item| item["name"] == "test_size_idx")
            .expect("list_indices must include test_size_idx");

        let entries = index_item["entries"]
            .as_u64()
            .expect("entries must be an integer");
        let data_size = index_item["dataSize"]
            .as_u64()
            .expect("dataSize must be an integer");
        let file_size = index_item["fileSize"]
            .as_u64()
            .expect("fileSize must be an integer");

        // Verify byte semantics:
        // 1. Both values are integers (JSON numbers parsed as u64 above)
        // 2. dataSize <= fileSize (data is subset of total file size)
        // 3. fileSize > 0 for non-empty index
        assert!(
            data_size <= file_size,
            "dataSize ({}) should be <= fileSize ({})",
            data_size,
            file_size
        );
        assert!(file_size > 0, "fileSize should be > 0 for non-empty index");

        // Verify entries count matches document count
        assert_eq!(entries, 2, "entries should match document count");
    }

    /// TODO: Document list_indices_excludes_publication_roots_and_paginates_visible_tenants.
    #[tokio::test]
    async fn list_indices_excludes_publication_roots_and_paginates_visible_tenants() {
        let tmp = tempfile::tempdir().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("products").unwrap();
        std::fs::create_dir_all(tmp.path().join(".publication")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".publication_quarantine")).unwrap();

        let app = Router::new()
            .route("/1/indexes", get(list_indices))
            .with_state(Arc::clone(&state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/1/indexes?page=0&hitsPerPage=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let names: Vec<_> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["products"]);
        assert_eq!(body["nbPages"], 1);
    }

    /// List results use the same namespace validator as create/copy/delete.
    #[tokio::test]
    async fn list_indices_excludes_server_owned_data_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("products").unwrap();
        std::fs::create_dir_all(tmp.path().join("_shadow")).unwrap();
        std::fs::create_dir_all(tmp.path().join("analytics")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".publication")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".publication_quarantine")).unwrap();

        let app = Router::new()
            .route("/1/indexes", get(list_indices))
            .with_state(Arc::clone(&state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/1/indexes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let names: Vec<_> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["products"]);
        assert_eq!(body["nbPages"], 1);
    }
}

#[derive(Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct OperationIndexRequest {
    pub operation: String,
    pub destination: String,
    pub scope: Option<Vec<String>>,
    /// Keep the destination unchanged if an unscoped copy's source is absent.
    #[serde(rename = "requireSource")]
    pub require_source: Option<bool>,
    /// Ordinary move only: repeats with the same id get the same task.
    #[serde(rename = "requestId")]
    pub request_id: Option<String>,
}

/// Move or copy an index
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/operation",
    tag = "indices",
    params(
        ("indexName" = String, Path, description = "Source index name")
    ),
    request_body = OperationIndexRequest,
    responses(
        (status = 200, description = "Operation completed successfully", body = serde_json::Value),
        (status = 400, description = "Invalid operation or JSON syntax"),
        (status = 403, description = "API key does not allow the source or destination"),
        (status = 404, description = "Index not found"),
        (status = 409, description = "Native copy and move are unavailable on HA indexes"),
        (status = 422, description = "Invalid or incomplete operation payload")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn operation_index(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
    key: crate::auth::RequestKey,
    Json(req): Json<OperationIndexRequest>,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    if !key.allows_index(&index_name) || !key.allows_index(&req.destination) {
        return Err(crate::auth::invalid_api_credentials_flapjack_error());
    }
    // HA delegates this typed preflight here, then retains its existing refusal.
    // No native copy or move may enter the ordinary publication path under HA.
    if state.manager.ha_log().is_some() {
        return Err(FlapjackError::HaOperationRefused);
    }
    if !matches!(req.operation.as_str(), "copy" | "move") {
        return Err(FlapjackError::InvalidQuery(format!(
            "Unknown operation: {}",
            req.operation
        )));
    }
    let pending_move = req.operation == "move";
    if req.require_source.is_some()
        && (req.scope.is_some() || !(req.operation == "copy" || pending_move))
    {
        return Err(FlapjackError::InvalidQuery(
            "requireSource is only supported for unscoped copy or move".into(),
        ));
    }
    if req.request_id.is_some() && !pending_move {
        return Err(FlapjackError::InvalidQuery(
            "requestId is only supported for an ordinary move".into(),
        ));
    }
    if req
        .request_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 512)
    {
        return Err(FlapjackError::InvalidQuery(
            "requestId must be 1 to 512 bytes".into(),
        ));
    }
    flapjack::validate_index_name(&index_name)?;
    flapjack::validate_index_name(&req.destination)?;
    if index_name == req.destination {
        return Err(FlapjackError::InvalidQuery(
            "Source and destination index names must differ".into(),
        ));
    }
    // Full index reach needs no settings authorization read. Restricted callers
    // capture finite authority, on the blocking pool for rename-window waits.
    let authorized_links = if key.has_index_restrictions() {
        let state = Arc::clone(&state);
        let source = index_name.clone();
        let request = req.clone();
        Some(
            tokio::task::spawn_blocking(move || {
                admit_operation_links(&state, &source, &request, &key)
            })
            .await
            .map_err(|error| FlapjackError::Io(format!("operation preflight failed: {error}")))??,
        )
    } else {
        None
    };
    if pending_move {
        return start_pending_move(state, index_name, req, authorized_links).await;
    }
    let mut copied = None;
    let task = match req.operation.as_str() {
        "move" => {
            let task = state
                .manager
                .move_index(&index_name, &req.destination)
                .await?;
            replicate_index_operation_oplog_entry(
                &state,
                &req.destination,
                "move_index",
                serde_json::json!({
                    "source": index_name.clone(),
                    "destination": req.destination.clone()
                }),
            )
            .await?;
            task
        }
        "copy" => {
            let guarded = req.require_source == Some(true) && req.scope.is_none();
            let held = if guarded {
                Some(
                    state
                        .manager
                        .copy_index_requiring_source_held(
                            &index_name,
                            &req.destination,
                            authorized_links.as_deref(),
                        )
                        .await?,
                )
            } else {
                None
            };
            let (task, did_copy) = if let Some(ref held) = held {
                copied = Some(held.copied());
                (held.task().clone(), held.copied())
            } else {
                (
                    state
                        .manager
                        .copy_index_from_request(
                            &index_name,
                            &req.destination,
                            req.scope.as_deref(),
                            authorized_links.as_deref(),
                        )
                        .await?,
                    true,
                )
            };

            if did_copy {
                let source_index_dir = state.manager.base_path.join(&index_name);
                let source_settings = state
                    .manager
                    .get_settings(&index_name)
                    .and_then(|s| serde_json::to_value(s.as_ref()).ok())
                    .unwrap_or(serde_json::Value::Null);
                let source_synonyms =
                    read_optional_json_file(&source_index_dir.join("synonyms.json"));
                let source_rules = read_optional_json_file(&source_index_dir.join("rules.json"));
                #[cfg(test)]
                copy_require_source_tests::followup::before_copy_log(&state.manager.base_path)
                    .await;
                let payload = serde_json::json!({
                    "source": index_name.clone(), "destination": req.destination.clone(),
                    "scope": req.scope.clone(), "source_settings": source_settings,
                    "source_synonyms": source_synonyms, "source_rules": source_rules
                });
                if let Some(held) = held {
                    if let Some(entry) = held.finish_log(payload).await? {
                        replicate_verified_oplog_entry(&state, &index_name, entry);
                    }
                } else {
                    replicate_index_operation_oplog_entry(
                        &state,
                        &index_name,
                        "copy_index",
                        payload,
                    )
                    .await?;
                }
            }
            task
        }
        _ => {
            return Err(FlapjackError::InvalidQuery(format!(
                "Unknown operation: {}",
                req.operation
            )))
        }
    };

    let mut response = serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    });
    if let Some(did_copy) = copied {
        response["copied"] = serde_json::json!(did_copy);
    }
    Ok(Json(response))
}

/// Only a failed move proven to leave both indexes unchanged carries this
/// marker. Other failures answer the same final 400 with `task_failed`.
pub(crate) const MOVE_FAILED_PREFIX: &str = "move failed: ";

/// Query of [`read_move_request`].
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct MoveRequestQuery {
    /// The `requestId` the move was sent with.
    #[serde(rename = "requestId")]
    pub request_id: String,
}

/// Read the move this engine accepted under a `requestId`, for a client that
/// lost the move's answer. Changes nothing, takes no fence or admission.
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/operation",
    tag = "indices",
    params(
        ("indexName" = String, Path, description = "Source index name the move was sent to"),
        MoveRequestQuery
    ),
    responses(
        (status = 200, description = "The move's task: taskID and status (notPublished or published)", body = serde_json::Value),
        (status = 400, description = "MOVE failed: move_failed proves both indexes unchanged; task_failed gives no outcome guarantee", body = crate::handlers::tasks::TaskErrorResponse),
        (status = 404, description = "No move was accepted under this requestId for this index (`code`: `move_request_unknown`)")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn read_move_request(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
    Query(query): Query<MoveRequestQuery>,
) -> Result<Json<serde_json::Value>, crate::error_response::HandlerError> {
    let Some(task_id) = state
        .manager
        .accepted_move_task(&index_name, &query.request_id)?
    else {
        return Err(crate::error_response::HandlerError::Coded {
            status: axum::http::StatusCode::NOT_FOUND,
            code: "move_request_unknown".into(),
            message: "No move was accepted with this requestId for this index".into(),
        });
    };
    let task = state.manager.get_task(&task_id.to_string())?;
    let status = super::tasks::map_task_status_to_algolia(&task.status)?;
    Ok(Json(
        serde_json::json!({"taskID": task_id, "status": status.status}),
    ))
}

/// Copying a settings file installs its links as surely as a settings request.
fn admit_operation_links(
    state: &AppState,
    source: &str,
    req: &OperationIndexRequest,
    key: &crate::auth::RequestKey,
) -> Result<Vec<String>, FlapjackError> {
    let read = |name: &str| {
        let unreadable = || FlapjackError::InvalidQuery("Index settings could not be read".into());
        state.manager.read_index_files(name, || {
            match std::fs::read(state.manager.base_path.join(name).join("settings.json")) {
                Ok(bytes) => {
                    flapjack::index::settings::IndexSettings::from_reader(bytes.as_slice())
                        .map_err(|_| unreadable())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(flapjack::index::settings::IndexSettings::default())
                }
                Err(_) => Err(unreadable()),
            }
        })
    };
    let copies_settings = req.operation == "move"
        || req
            .scope
            .as_ref()
            .is_none_or(|scopes| scopes.iter().any(|scope| scope == "settings"));
    if !copies_settings {
        return Ok(Vec::new());
    }
    let previous = read(&req.destination)?;
    let missing_noop = !state.manager.base_path.join(source).is_dir()
        && (req.operation == "move" || req.require_source == Some(true));
    let next = if copies_settings && !missing_noop {
        read(source)?
    } else {
        previous.clone()
    };
    key.require_indexes(
        flapjack::index::replica::changed_replica_links(&previous, &next)?
            .iter()
            .map(String::as_str),
    )?;
    let mut names: Vec<String> = previous
        .replicas
        .iter()
        .flatten()
        .chain(next.replicas.iter().flatten())
        .map(|entry| {
            flapjack::index::replica::parse_replica_entry(entry)
                .map(|entry| entry.name().to_owned())
        })
        .collect::<Result<_, _>>()?;
    names.extend(previous.primary.into_iter().chain(next.primary));
    // A replay must also authorize the original receipt's admitted targets,
    // even when the source was removed and those names no longer appear here.
    if let Some(id) = req.request_id.as_deref() {
        let original = state.manager.accepted_move_link_names(source, id)?;
        key.require_indexes(original.iter().map(String::as_str))?;
        names.extend(original);
    }
    names.retain(|name| key.allows_index(name));
    names.sort();
    names.dedup();
    Ok(names)
}

/// Ordinary (non-HA) move: durably accept, answer once both indexes are
/// fenced, and finish in the background. The task id is in the source's
/// namespace, because the stock client polls the task on the source index.
async fn start_pending_move(
    state: Arc<AppState>,
    source: String,
    req: OperationIndexRequest,
    authorized_links: Option<Vec<String>>,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    // The job keeps this request's mutation permit until its final record is
    // written, so taking the release write fence waits for a running move and
    // no move is accepted under the fence.
    let permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok())
        .ok_or_else(|| FlapjackError::IndexPaused(source.clone()))?;
    let accepted = state.manager.accept_pending_move(
        &source,
        &req.destination,
        req.require_source == Some(true),
        req.request_id.as_deref(),
        authorized_links.as_deref(),
    )?;
    if let Some(job) = accepted.job {
        spawn_pending_move(Arc::clone(&state), job, permit);
    }
    // A repeat of the same requestId answers no earlier than the first did.
    flapjack::index::manager::AcceptedMove::answerable(accepted.signal).await;
    Ok(Json(serde_json::json!({
        "taskID": accepted.task_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

/// Copy, digest and activation block: keep them off the async workers, and
/// off the settings queue (its single consumer serves every index). A panic
/// would leave a half-applied move behind a pending task: end the process
/// instead, and let startup replay finish or fail it. A successful move's
/// record is terminal before its fences drop (a record that cannot be written
/// there aborts while they are held). A failed move changed neither index, so
/// its record may be written after them; if even that fails, abort too.
fn spawn_pending_move(
    state: Arc<AppState>,
    job: flapjack::index::manager::MoveJob,
    permit: crate::pause_registry::MutationPermit,
) {
    let runtime = tokio::runtime::Handle::current();
    let handle = tokio::task::spawn_blocking(move || {
        runtime.block_on(async move {
            // The job's own permit also admits its replication row while a
            // release fence waits for the job.
            let run = run_pending_move(&state, job.record, Some(job.signal));
            if let Err(error) = crate::pause_registry::scope_request_mutation(permit, run).await {
                tracing::error!(%error, "pending move could not record its outcome; aborting");
                std::process::abort();
            }
        })
    });
    tokio::spawn(async move {
        if let Err(error) = handle.await {
            if error.is_panic() {
                tracing::error!("pending move panicked; aborting so startup replay owns it");
                std::process::abort();
            }
        }
    });
}

/// Run or replay one recorded move to a terminal task status. Startup replay
/// calls this before the listener opens, with no answer to signal.
pub(crate) async fn run_pending_move(
    state: &AppState,
    record: flapjack::index::manager::settings_tasks::SettingsTaskRecord,
    signal: Option<Arc<tokio::sync::watch::Sender<flapjack::index::manager::MoveSignal>>>,
) -> Result<(), FlapjackError> {
    let field = |name: &str| record.intent[name].as_str().unwrap_or_default().to_string();
    let (source, destination) = (field("source"), field("destination"));
    let require_source = record.intent["requireSource"] == serde_json::json!(true);
    #[cfg(test)]
    state
        .manager
        .move_test_step(flapjack::index::manager::MoveTestStep::BeforeFences)
        .await;
    let result = state
        .manager
        .move_index_for_task(
            &source,
            &destination,
            require_source,
            record.task.numeric_id,
            signal.clone(),
        )
        .await;
    let recorded = match result {
        // The record is already terminal on disk: it was written before the
        // fences were released. The replication row is appended after them,
        // so a waiting DELETE/move/copy of the destination can refuse it; task
        // reads show `published` only after that append.
        Ok(()) => {
            #[cfg(test)]
            state
                .manager
                .move_test_step(flapjack::index::manager::MoveTestStep::AfterFences)
                .await;
            if let Err(error) = replicate_index_operation_oplog_entry(
                state,
                &destination,
                "move_index",
                serde_json::json!({"source": source, "destination": destination}),
            )
            .await
            {
                tracing::warn!(%error, %destination, "move replication row not appended");
            }
            state
                .manager
                .show_published_move(record.task.numeric_id)
                .await
        }
        Err(error) => {
            let message = if state
                .manager
                .pending_move_failure_is_unchanged(record.task.numeric_id)
            {
                format!("{MOVE_FAILED_PREFIX}{error}")
            } else {
                format!("move outcome unavailable: {error}")
            };
            state
                .manager
                .finish_pending_move(&record, flapjack::TaskStatus::Failed(message))
        }
    };
    if let Some(signal) = signal {
        signal.send_replace(flapjack::index::manager::MoveSignal::Ended);
    }
    recorded
}

#[cfg(test)]
#[path = "indices/oplog_tests.rs"]
mod oplog_tests;

#[cfg(test)]
#[path = "indices/copy_require_source_tests.rs"]
mod copy_require_source_tests;

#[cfg(test)]
#[path = "indices/move_pending_task_tests.rs"]
mod move_pending_task_tests;
