//! Stub summary for rules.rs.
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
use flapjack::index::rules::{Rule, RuleStore};

// Admission only: old saved rules/replay retain their stored payload. Query-time
// application ignores an invalid radius through the same shared parser.
fn validate_rule_radius(rule: &Rule) -> Result<(), HandlerError> {
    if let Some(radius) = rule
        .consequence
        .params
        .as_ref()
        .and_then(|params| params.around_radius.as_ref())
    {
        if flapjack::query::geo::parse_around_radius(radius).is_none() {
            return Err(HandlerError::bad_request(format!(
                "Invalid aroundRadius for rule '{}': expected an integer of at least 1 or \"all\"",
                rule.object_id
            )));
        }
    }
    Ok(())
}

/// Retrieve a query rule by its object ID from the specified index.
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/rules/{objectID}",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Rule ID")
    ),
    responses(
        (status = 200, description = "Rule retrieved", body = serde_json::Value),
        (status = 404, description = "Rule not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_rule(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
) -> Result<Json<Rule>, HandlerError> {
    validate_index_http(&index_name)?;
    let Some(store) = load_existing_store_async::<RuleStore>(&state, &index_name)
        .await
        .map_err(resource_read_error)?
    else {
        return Err(HandlerError::not_found(format!(
            "Rule {} not found",
            object_id
        )));
    };

    store
        .get(&object_id)
        .cloned()
        .ok_or_else(|| HandlerError::not_found(format!("Rule {} not found", object_id)))
        .map(Json)
}

/// Save or update a single query rule in the specified index.
#[utoipa::path(
    put,
    path = "/1/indexes/{indexName}/rules/{objectID}",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Rule ID")
    ),
    request_body(content = serde_json::Value, description = "Rule data"),
    responses(
        (status = 200, description = "Rule saved", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn save_rule(
    State(state): State<Arc<AppState>>,
    Path((index_name, _object_id)): Path<(String, String)>,
    Json(rule): Json<Rule>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    validate_index_http(&index_name)?;
    validate_rule_radius(&rule)?;
    if state.manager.ha_log().is_some() {
        let mut response = crate::ha_log::metadata_write(
            &state,
            &index_name,
            "save_rule",
            serde_json::to_value(&rule).map_err(HandlerError::internal)?,
        )
        .await?;
        response.0["id"] = serde_json::Value::String(rule.object_id.to_owned());
        return Ok(response);
    }
    save_resource_item_with_cause::<RuleStore>(
        state.manager.as_ref(),
        &index_name,
        rule.clone(),
        flapjack::index::manager::CreateCause::WriteTarget,
    )
    .map_err(resource_write_error)?;

    state
        .manager
        .append_oplog(
            &index_name,
            "save_rule",
            serde_json::to_value(&rule).unwrap_or_default(),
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
        "id": rule.object_id
    })))
}

/// Delete a query rule from the specified index by its object ID.
#[utoipa::path(
    delete,
    path = "/1/indexes/{indexName}/rules/{objectID}",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("objectID" = String, Path, description = "Rule ID")
    ),
    responses(
        (status = 200, description = "Rule deleted", body = serde_json::Value),
        (status = 404, description = "Rule not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn delete_rule(
    State(state): State<Arc<AppState>>,
    Path((index_name, object_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        validate_index_http(&index_name)?;
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "delete_rule",
            serde_json::json!({"objectID":object_id}),
        )
        .await;
    }
    validate_index_http(&index_name)?;
    // The append receipt retains this generation until its task is registered.
    let Some(_publication) =
        delete_resource_item_and_publish::<RuleStore>(&state, &index_name, &object_id)
            .await
            .map_err(resource_write_error)?
    else {
        return Err(HandlerError::not_found(format!(
            "Rule {} not found",
            object_id
        )));
    };

    let task = state
        .manager
        .make_noop_task(&index_name)
        .map_err(resource_write_error)?;
    Ok(Json(serde_json::json!({
        "taskID": task.numeric_id,
        "updatedAt": chrono::Utc::now().to_rfc3339()
    })))
}

/// Batch create or update multiple query rules in the specified index.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/rules/batch",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Array of rules"),
    responses(
        (status = 200, description = "Rules saved", body = serde_json::Value),
        (status = 400, description = "Invalid query parameter value")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn save_rules(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    Query(params): Query<HashMap<String, String>>,
    Json(rules): Json<Vec<Rule>>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    for rule in &rules {
        validate_rule_radius(rule)?;
    }
    if state.manager.ha_log().is_some() {
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        let replace = parse_bool_query_param(&params, "clearExistingRules")?;
        let _forward = parse_bool_query_param(&params, "forwardToReplicas")?;
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "save_rules",
            serde_json::json!({"rules":rules,"clearExisting":replace}),
        )
        .await;
    }
    let clear_existing = parse_bool_query_param(&params, "clearExistingRules")?;
    let rules_json: Vec<serde_json::Value> = rules
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or_default())
        .collect();
    let store = save_resource_batch_with_cause::<RuleStore, _>(
        state.manager.as_ref(),
        &index_name,
        rules,
        clear_existing,
        flapjack::index::manager::CreateCause::WriteTarget,
    )
    .map_err(resource_write_error)?;

    // Forward rules to replicas if requested
    let forward_to_replicas = parse_bool_query_param(&params, "forwardToReplicas")?;
    if forward_to_replicas {
        forward_store_to_replicas::<RuleStore>(state.manager.as_ref(), &index_name, &store)
            .map_err(resource_write_error)?;
    }

    state
        .manager
        .append_oplog(
            &index_name,
            "save_rules",
            serde_json::json!({"rules": rules_json, "clearExisting": clear_existing}),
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

/// Remove all query rules from the specified index.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/rules/clear",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "Rules cleared", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn clear_rules(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
) -> Result<Json<serde_json::Value>, HandlerError> {
    if state.manager.ha_log().is_some() {
        return crate::ha_log::metadata_write(
            &state,
            &index_name,
            "clear_rules",
            serde_json::json!({}),
        )
        .await;
    }
    clear_resource_store::<RuleStore>(state.manager.as_ref(), &index_name)
        .map_err(resource_write_error)?;
    state
        .manager
        .append_oplog(&index_name, "clear_rules", serde_json::json!({}))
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
pub struct SearchRulesRequest {
    #[serde(default)]
    pub query: String,

    #[serde(default)]
    pub page: usize,

    #[serde(rename = "hitsPerPage", default = "default_hits_per_page")]
    pub hits_per_page: usize,
}

fn default_hits_per_page() -> usize {
    20
}

/// Search for query rules in the specified index with optional filtering.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/rules/search",
    tag = "rules",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Search parameters"),
    responses(
        (status = 200, description = "Matching rules", body = serde_json::Value)
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn search_rules(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    Json(req): Json<SearchRulesRequest>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    let store = load_store_or_empty_async::<RuleStore>(&state, &index_name)
        .await
        .map_err(resource_read_error)?;

    let (hits, total) = store.search(&req.query, req.page, req.hits_per_page);
    let nb_pages = safe_nb_pages(total, req.hits_per_page);

    Ok(Json(serde_json::json!({
        "hits": hits,
        "nbHits": total,
        "page": req.page,
        "nbPages": nb_pages
    })))
}

#[cfg(test)]
#[path = "rule_radius_tests.rs"]
mod rule_radius_tests;
