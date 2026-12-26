//! Private admin controls for the experimental, per-index S3 log.
mod replace_job;
mod replacement;
use super::AppState;
use crate::error_response::HandlerError;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
pub use replace_job::{start as replace_start, status as replace_status};
pub use replacement::replace;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromoteRequest {
    tenant_id: String,
    promotion_number: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusQuery {
    tenant_id: String,
    #[cfg(feature = "fault-injection")]
    test_wait_read_frontier_requested: Option<u64>,
}

pub async fn promote(
    State(state): State<Arc<AppState>>,
    Json(request): Json<PromoteRequest>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    flapjack::validate_index_name(&request.tenant_id)?;
    if request.promotion_number == 0 {
        return Err(HandlerError::bad_request(
            "Promotion number must be positive",
        ));
    }
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    if !log.contains_index(&request.tenant_id) {
        return Err(HandlerError::not_found("HA identity is not configured"));
    }
    let permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok())
        .ok_or_else(|| {
            HandlerError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Mutations are fenced".to_owned(),
            ))
        })?;
    // Entry and Drop also invalidate scopes admitted while promotion was waiting
    // for the uploader. No HTTP retry reference crosses a takeover or cancellation.
    let _retry_epoch = state
        .idempotency_cache
        .retry_adoption
        .promotion(&request.tenant_id);
    match log
        .promote_with_permit(
            &state.manager,
            &request.tenant_id,
            request.promotion_number,
            permit,
        )
        .await
    {
        Ok(true) => Ok(Json(log.status(&request.tenant_id).await?)),
        Ok(false) => Err((
            StatusCode::CONFLICT,
            "Promotion intent was refused; inspect HA status".to_owned(),
        )
            .into()),
        Err(error) => {
            tracing::warn!(tenant=request.tenant_id, %error, "HA promotion is not confirmed");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Promotion is not confirmed; repeat the same promotion number".to_owned(),
            )
                .into())
        }
    }
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    flapjack::validate_index_name(&query.tenant_id)?;
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    // Sorted views use their registered primary's data and source positions,
    // just as the public task lookup resolves the canonical HA view owner.
    let tenant = if log.contains_index(&query.tenant_id) {
        query.tenant_id
    } else {
        state
            .manager
            .ha_replica_primary(&query.tenant_id)?
            .unwrap_or(query.tenant_id)
    };
    if !log.contains_index(&tenant) {
        return Err(HandlerError::not_found("HA identity is not configured"));
    }
    #[cfg(feature = "fault-injection")]
    if let Some(minimum) = query.test_wait_read_frontier_requested {
        log.wait_read_frontier_requested_for_test(&tenant, minimum)
            .await?;
    }
    Ok(Json(log.status(&tenant).await?))
}

pub async fn list_indexes(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    Ok(Json(serde_json::json!({"indexes": log.statuses().await?})))
}

pub async fn register_index(
    State(state): State<Arc<AppState>>,
    Json(request): Json<flapjack::index::ha_log::IndexRegistration>,
) -> Result<(StatusCode, Json<serde_json::Value>), HandlerError> {
    use flapjack::index::ha_log::RegistrationOutcome;
    request
        .validate()
        .map_err(|e| HandlerError::bad_request(e.to_string()))?;
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    let permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok())
        .ok_or_else(|| {
            HandlerError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Mutations are fenced".to_owned(),
            ))
        })?;
    let outcome = log
        .register_index(&state.manager, request.clone())
        .await
        .map_err(|error| {
            tracing::warn!(tenant=request.tenant_id, %error, "HA registration was not persisted");
            HandlerError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Registration was not persisted; repeat the same request".to_owned(),
            ))
        })?;
    match outcome {
        RegistrationOutcome::Conflict(reason) => {
            return Err((StatusCode::CONFLICT, reason.to_owned()).into())
        }
        RegistrationOutcome::Busy => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Local removal is still running".to_owned(),
            )
                .into())
        }
        RegistrationOutcome::Existing => {}
        RegistrationOutcome::Created(context) => {
            let owner = Arc::clone(log);
            let manager = Arc::clone(&state.manager);
            let worker_context = context.clone();
            let handle = tokio::spawn(async move {
                let _permit = permit;
                let result = async {
                    let pin = worker_context.pin(&manager, &owner)?;
                    crate::ha_log::restore_registered_index(
                        &manager,
                        &owner,
                        &worker_context,
                        pin.clone(),
                    )
                    .await?;
                    owner.activate_index(&manager, &worker_context).await
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(tenant=worker_context.registration().tenant_id, %error, "HA registration requires rebuild");
                    worker_context.fail(error);
                }
            });
            log.track_index_worker(&context, handle);
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "tenant_id":request.tenant_id,"identity":request.identity,"snapshots":request.snapshots
        })),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveRequest {
    tenant_id: String,
    identity: String,
    #[serde(default)]
    retire: bool,
}

pub async fn remove_index(
    State(state): State<Arc<AppState>>,
    Json(request): Json<RemoveRequest>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    use flapjack::index::ha_log::RemovalOutcome;
    flapjack::validate_index_name(&request.tenant_id)?;
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    let permit = crate::pause_registry::request_mutation_permit()
        .or_else(|| state.global_mutation_fence.try_admit_mutation().ok())
        .ok_or_else(|| {
            HandlerError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Mutations are fenced".to_owned(),
            ))
        })?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        if request.retire {
            log.retire_index(
                &state.manager,
                &request.tenant_id,
                &request.identity,
                permit,
            )
            .await
        } else {
            log.remove_index(
                &state.manager,
                &request.tenant_id,
                &request.identity,
                permit,
            )
            .await
        }
    })
    .await;
    match result {
        Ok(Ok(RemovalOutcome::Removed)) => Ok(Json(
            serde_json::json!({"tenant_id":request.tenant_id,"status":"removed"}),
        )),
        Ok(Ok(RemovalOutcome::Unknown)) => {
            Err(HandlerError::not_found("HA identity is not configured"))
        }
        Ok(Ok(RemovalOutcome::IdentityMismatch)) => Err((
            StatusCode::CONFLICT,
            "Registered identity differs".to_owned(),
        )
            .into()),
        Ok(Ok(RemovalOutcome::Writer)) => Err((
            StatusCode::CONFLICT,
            "This engine is still the writer".to_owned(),
        )
            .into()),
        Ok(Err(error)) => {
            tracing::warn!(tenant=request.tenant_id, %error, "HA local removal is not settled");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                if request.retire {
                    "Retirement is held; local cleanup or remote upload settlement is incomplete"
                        .to_owned()
                } else {
                    "Local removal is not settled; repeat the same request".to_owned()
                },
            )
                .into())
        }
        Err(_) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Local removal is still running; repeat the same request".to_owned(),
        )
            .into()),
    }
}
