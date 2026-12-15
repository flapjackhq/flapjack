//! Private replacement staging shares the ordinary batch record validators.
use crate::error_response::HandlerError;
use crate::handlers::{objects, AppState};
use axum::{extract::State, http::StatusCode, Json};
use flapjack::index::ha_log::{replace_commit::Commit, replace_stage::Stage};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageRequest {
    tenant_id: String,
    id: String,
    part: u64,
    records: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRequest {
    tenant_id: String,
    id: String,
    parts: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum ReplaceRequest {
    Stage(StageRequest),
    Commit(CommitRequest),
}

pub async fn replace(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ReplaceRequest>,
) -> Result<Json<Value>, HandlerError> {
    let tenant = match &request {
        ReplaceRequest::Stage(request) => &request.tenant_id,
        ReplaceRequest::Commit(request) => &request.tenant_id,
    }
    .clone();
    flapjack::validate_index_name(&tenant)?;
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    crate::ha_log::admit_document_index(&state.manager, &tenant)?;
    let context = log
        .index_context(&tenant)
        .ok_or(flapjack::FlapjackError::WriteAckTimeout)?;
    let (operation, payload) = {
        let _pin = context.pin(&state.manager, log)?;
        match request {
            ReplaceRequest::Stage(request) => (
                "replace_stage_vectors",
                prepare_stage(&state, &tenant, request)?,
            ),
            ReplaceRequest::Commit(request) => (
                "replace_commit",
                serde_json::to_value(Commit {
                    id: request.id,
                    parts: request.parts,
                })?,
            ),
        }
    };
    let task = state
        .manager
        .enqueue_ha_metadata(&tenant, operation, payload, Some(context.generation()))
        .await?;
    if let Err(error) = state.manager.wait_for_write_durable(&task.id).await {
        if flapjack::index::ha_log::replace_stage::is_conflict(&error) {
            return Err((
                StatusCode::CONFLICT,
                "Replacement conflicts with its staged or committed state".to_owned(),
            )
                .into());
        }
        if error
            .to_string()
            .contains(flapjack::index::ha_log::replace_stage::EMBEDDING_UNAVAILABLE)
        {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Replacement embedding unavailable; repeat the identical request".to_owned(),
            )
                .into());
        }
        return Err(error.into());
    }
    // A duplicate has no new conditional PUT to discover a takeover. Check the
    // immutable remote tail before acknowledging this admin operation as well.
    log.confirm_replacement_tail(&tenant, context.generation())
        .await
        .map_err(|_| {
            HandlerError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Replacement is not confirmed; repeat the identical request".to_owned(),
            ))
        })?;
    Ok(Json(
        serde_json::json!({"taskID":task.numeric_id,"updatedAt":chrono::Utc::now().to_rfc3339()}),
    ))
}

fn prepare_stage(
    state: &AppState,
    tenant: &str,
    request: StageRequest,
) -> Result<Value, HandlerError> {
    let mut stage = Stage {
        id: request.id,
        part: request.part,
        vectors: vec![None; request.records.len()],
        records: request.records,
    };
    stage.validate_limits()?;
    let mut prepared = Vec::with_capacity(stage.records.len());
    for (position, record) in stage.records.into_iter().enumerate() {
        let mut body: HashMap<String, Value> = serde_json::from_value(record)
            .map_err(|_| HandlerError::bad_request("Replacement records must be objects"))?;
        let id = objects::batch::required_object_id(&body, "replace_stage")?;
        objects::check_record_size_at(&body, Some(position), Some(&id))?;
        body.remove("objectID");
        let document = flapjack::types::Document::from_body(id, body);
        objects::validate_prepared_document(state, tenant, &document, Some(position))?;
        prepared.push(document.to_json());
    }
    stage.records = prepared;
    Ok(serde_json::to_value(stage)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A replacement record keeps a body `id` as an ordinary attribute; only
    /// `objectID` names it.
    #[tokio::test]
    async fn staged_record_keeps_body_id_as_an_attribute() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&tmp).build();
        state.manager.create_tenant("docs").unwrap();
        let request = StageRequest {
            tenant_id: "docs".into(),
            id: "stage".into(),
            part: 0,
            records: vec![serde_json::json!({"objectID":"r","id":"old","t":1})],
        };
        let stage = match prepare_stage(&state, "docs", request) {
            Ok(stage) => stage,
            Err(error) => panic!(
                "the record must stage: {}",
                axum::response::IntoResponse::into_response(error).status()
            ),
        };
        assert_eq!(
            stage["records"],
            serde_json::json!([{"_id":"r","id":"old","t":1}])
        );
    }
}

#[cfg(test)]
mod geo_legacy_stage_tests {
    use super::*;
    #[tokio::test]
    async fn geo_admission_legacy_private_stage_preserves_stored_coordinates() {
        let root = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
        state.manager.create_tenant("docs").unwrap();
        let records = vec![
            serde_json::json!({"objectID":"strings","_geoloc":{"lat":"45","lng":"90"}}),
            serde_json::json!({"objectID":"range","_geoloc":{"lat":91,"lng":181}}),
        ];
        let stage = prepare_stage(
            &state,
            "docs",
            StageRequest {
                tenant_id: "docs".into(),
                id: "legacy-stage".into(),
                part: 0,
                records: records.clone(),
            },
        )
        .unwrap_or_else(|error| {
            panic!(
                "private stage must preserve stored coordinates: {}",
                axum::response::IntoResponse::into_response(error).status()
            )
        });
        for (stored, expected) in stage["records"].as_array().unwrap().iter().zip(&records) {
            assert_eq!(stored["_geoloc"], expected["_geoloc"]);
            assert_eq!(stored["_id"], expected["objectID"]);
        }
        state.manager.graceful_shutdown().await;
    }
}
