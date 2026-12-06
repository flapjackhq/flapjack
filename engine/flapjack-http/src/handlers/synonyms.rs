//! Stub summary for synonyms.rs.
use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    index_resource_store::{
        clear_resource_store, delete_resource_item_and_publish, forward_store_to_replicas,
        load_existing_store_async, load_store_or_empty_async, resource_read_error,
        resource_write_error, save_resource_batch_with_cause, save_resource_item_with_cause,
    },
    safe_nb_pages,
    settings::parse_bool_query_param,
    AppState,
};
use crate::error_response::HandlerError;
use crate::extractors::{validate_index_http, ValidatedIndexName};
use flapjack::index::synonyms::{Synonym, SynonymStore};

/// Retrieve a synonym entry by its object ID from the specified index.
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/synonyms/{objectID}",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Synonym ID")
    ),
    responses(
        (status = 200, description = "Synonym retrieved", body = serde_json::Value),
        (status = 404, description = "Synonym not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_synonym(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
) -> Result<Json<Synonym>, HandlerError> {
    validate_index_http(&index_name)?;
    let Some(store) = load_existing_store_async::<SynonymStore>(&state, &index_name)
        .await
        .map_err(resource_read_error)?
    else {
        return Err(HandlerError::not_found(format!(
            "Synonym {} not found",
            object_id
        )));
    };

    store
        .get(&object_id)
        .cloned()
        .ok_or_else(|| HandlerError::not_found(format!("Synonym {} not found", object_id)))
        .map(Json)
}

/// Save or update a single synonym entry in the specified index.
#[utoipa::path(
    put,
    path = "/1/indexes/{indexName}/synonyms/{objectID}",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Synonym ID")
    ),
    request_body(content = serde_json::Value, description = "Synonym data"),
    responses(
        (status = 200, description = "Synonym saved", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn save_synonym(
    State(state): State<Arc<AppState>>,
    Path((index_name, _object_id)): Path<(String, String)>,
    Json(synonym): Json<Synonym>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        validate_index_http(&index_name)?;
        let mut response = crate::ha_log::metadata_write(
            &state,
            &index_name,
            "save_synonym",
            serde_json::to_value(&synonym).map_err(HandlerError::internal)?,
        )
        .await?;
        response.0["id"] = serde_json::Value::String(synonym.object_id().to_owned());
        return Ok(response);
    }
    validate_index_http(&index_name)?;
    save_resource_item_with_cause::<SynonymStore>(
        state.manager.as_ref(),
        &index_name,
        synonym.clone(),
        flapjack::index::manager::CreateCause::WriteTarget,
    )
    .map_err(resource_write_error)?;

    state
        .manager
        .append_oplog(
            &index_name,
            "save_synonym",
            serde_json::to_value(&synonym).unwrap_or_default(),
        )
        .await
        .map_err(resource_write_error)?;

    let task = state
        .manager
        .make_noop_task(&index_name)
        .map_err(resource_write_error)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339(),
        "id": synonym.object_id()
    })))
}

/// Delete a synonym entry from the specified index by its object ID.
#[utoipa::path(
    delete,
    path = "/1/indexes/{indexName}/synonyms/{objectID}",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Synonym ID")
    ),
    responses(
        (status = 200, description = "Synonym deleted", body = serde_json::Value),
        (status = 404, description = "Synonym not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn delete_synonym(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        validate_index_http(&index_name)?;
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "delete_synonym",
            serde_json::json!({"objectID":object_id}),
        )
        .await;
    }
    validate_index_http(&index_name)?;
    // The append receipt retains this generation until its task is registered.
    let Some(_publication) =
        delete_resource_item_and_publish::<SynonymStore>(&state, &index_name, &object_id)
            .await
            .map_err(resource_write_error)?
    else {
        return Err(HandlerError::not_found(format!(
            "Synonym {} not found",
            object_id
        )));
    };

    let task = state
        .manager
        .make_noop_task(&index_name)
        .map_err(resource_write_error)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "deletedAt": chrono::Utc::now().to_rfc3339()
    })))
}

/// Batch create or update multiple synonym entries in the specified index.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/synonyms/batch",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Array of synonyms"),
    responses(
        (status = 200, description = "Synonyms saved", body = serde_json::Value),
        (status = 400, description = "Invalid query parameter value")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn save_synonyms(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    Query(params): Query<HashMap<String, String>>,
    Json(synonyms): Json<Vec<Synonym>>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        let replace = parse_bool_query_param(&params, "replaceExistingSynonyms")?;
        let _forward = parse_bool_query_param(&params, "forwardToReplicas")?;
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "save_synonyms",
            serde_json::json!({"synonyms":synonyms,"replace":replace}),
        )
        .await;
    }
    let replace = parse_bool_query_param(&params, "replaceExistingSynonyms")?;

    let synonyms_json: Vec<serde_json::Value> = synonyms
        .iter()
        .map(|s| serde_json::to_value(s).unwrap_or_default())
        .collect();
    let store = save_resource_batch_with_cause::<SynonymStore, _>(
        state.manager.as_ref(),
        &index_name,
        synonyms,
        replace,
        flapjack::index::manager::CreateCause::WriteTarget,
    )
    .map_err(resource_write_error)?;

    // Forward synonyms to replicas if requested
    let forward_to_replicas = parse_bool_query_param(&params, "forwardToReplicas")?;
    if forward_to_replicas {
        forward_store_to_replicas::<SynonymStore>(state.manager.as_ref(), &index_name, &store)
            .map_err(resource_write_error)?;
    }

    state
        .manager
        .append_oplog(
            &index_name,
            "save_synonyms",
            serde_json::json!({"synonyms": synonyms_json, "replace": replace}),
        )
        .await
        .map_err(resource_write_error)?;

    let task = state
        .manager
        .make_noop_task(&index_name)
        .map_err(resource_write_error)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

/// Remove all synonym entries from the specified index.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/synonyms/clear",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "Synonyms cleared", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn clear_synonyms(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "clear_synonyms",
            serde_json::json!({}),
        )
        .await;
    }
    clear_resource_store::<SynonymStore>(state.manager.as_ref(), &index_name)
        .map_err(resource_write_error)?;
    state
        .manager
        .append_oplog(&index_name, "clear_synonyms", serde_json::json!({}))
        .await
        .map_err(resource_write_error)?;

    let task = state
        .manager
        .make_noop_task(&index_name)
        .map_err(resource_write_error)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

#[derive(Deserialize)]
pub struct SearchSynonymsRequest {
    #[serde(default)]
    pub query: String,

    #[serde(rename = "type")]
    pub synonym_type: Option<String>,

    #[serde(default)]
    pub page: usize,

    #[serde(rename = "hitsPerPage", default = "default_hits_per_page")]
    pub hits_per_page: usize,
}

fn default_hits_per_page() -> usize {
    20
}

/// Search for synonym entries in the specified index with optional filtering.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/synonyms/search",
    tag = "synonyms",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Search parameters"),
    responses(
        (status = 200, description = "Matching synonyms", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn search_synonyms(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    Json(req): Json<SearchSynonymsRequest>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    let store = load_store_or_empty_async::<SynonymStore>(&state, &index_name)
        .await
        .map_err(resource_read_error)?;

    let (hits, total) = store.search(
        &req.query,
        req.synonym_type.as_deref(),
        req.page,
        req.hits_per_page,
    );
    let nb_pages = safe_nb_pages(total, req.hits_per_page);

    Ok(Json(serde_json::json!({
        "hits": hits,
        "nbHits": total,
        "page": req.page,
        "nbPages": nb_pages
    })))
}
