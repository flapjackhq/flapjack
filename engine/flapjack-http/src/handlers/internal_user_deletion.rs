use super::insights::GdprDeleteState;
use crate::error_response::HandlerError;
use axum::{extract::State, http::StatusCode, Json};
use flapjack::analytics::collector::PARKED_EVENTS_UNRESOLVED;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase", deny_unknown_fields)]
pub enum Command {
    Check {
        #[serde(rename = "customerPrefix")]
        customer_prefix: Option<serde_json::Value>,
    },
    Apply {
        #[serde(rename = "customerPrefix")]
        customer_prefix: Option<serde_json::Value>,
        deletion: Deletion,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Deletion {
    user_token: String,
    indexes: Option<Vec<String>>,
    cutoff_ms: i64,
    #[serde(default)]
    profile_only: bool,
}

fn error(status: StatusCode, message: &str) -> HandlerError {
    HandlerError::Custom {
        status,
        message: message.to_owned(),
    }
}

fn validate(deletion: &Deletion, prefix: &str) -> Result<(), HandlerError> {
    if deletion.profile_only {
        return Err(HandlerError::Coded {
            status: StatusCode::CONFLICT,
            code: "SHARED_PROFILE_UNSUPPORTED".to_owned(),
            message: "Profiles are shared across customers on this server".to_owned(),
        });
    }
    let bad = |message: &str| error(StatusCode::BAD_REQUEST, message);
    let Some(indexes) = deletion
        .indexes
        .as_ref()
        .filter(|indexes| !indexes.is_empty())
    else {
        return Err(bad("An explicit non-empty index list is required"));
    };
    if indexes.iter().any(|index| !index.starts_with(prefix)) {
        return Err(bad("Every index must start with customerPrefix"));
    }
    if deletion.cutoff_ms < 0 {
        return Err(bad("cutoffMs must be non-negative"));
    }
    if indexes
        .iter()
        .any(|index| flapjack::validate_index_name(index).is_err())
        || flapjack::analytics::schema::validate_user_token(&deletion.user_token).is_err()
    {
        return Err(bad("Invalid index name or user token"));
    }
    Ok(())
}

pub async fn user_token_deletion(
    State(state): State<GdprDeleteState>,
    Json(command): Json<Command>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    let candidate = match &command {
        Command::Check { customer_prefix }
        | Command::Apply {
            customer_prefix, ..
        } => customer_prefix.as_ref().and_then(serde_json::Value::as_str),
    };
    let prefix = candidate
        .filter(|prefix| {
            prefix.len() == 33
                && prefix.ends_with('_')
                && prefix
                    .bytes()
                    .take(32)
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "customerPrefix must be 32 lowercase hexadecimal characters followed by _",
            )
        })?
        .to_owned();
    if state.analytics_collector.admission_root() != Some(state.profile_store_base_path.as_path()) {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Analytics admission root is unavailable",
        ));
    }
    if let Command::Apply { deletion, .. } = &command {
        validate(deletion, &prefix)?;
    }
    let is_check = matches!(&command, Command::Check { .. });
    let admission = state
        .analytics_collector
        .insight_request_gate()
        .write_owned()
        .await;
    let permit = crate::pause_registry::request_mutation_permit();
    let result = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let _admission = admission;
        let _permit = permit;
        match command {
            Command::Check { .. } => {
                let indexes = state
                    .analytics_collector
                    .event_indexes_for_prefix(&prefix)?;
                Ok(
                    json!({"protocol":1,"scope":"indexes","receiptTimeField":"received_at_ms",
                    "missingReceipt":"delete","profileDeletion":"unsupportedSharedProfile",
                    "indexes":indexes,"serverTimeMs":chrono::Utc::now().timestamp_millis()}),
                )
            }
            Command::Apply { deletion, .. } => {
                let indexes = deletion.indexes.unwrap();
                state
                    .analytics_collector
                    .purge_user_token_before_where_index(
                        &deletion.user_token,
                        deletion.cutoff_ms,
                        &|index| indexes.iter().any(|name| name == index),
                    )?;
                Ok(json!({"protocol":1,"applied":true,"cutoffMs":deletion.cutoff_ms}))
            }
        }
    })
    .await;
    let message = match result {
        Ok(Ok(body)) => return Ok(Json(body)),
        Ok(Err(reason)) if reason == PARKED_EVENTS_UNRESOLVED => PARKED_EVENTS_UNRESOLVED,
        _ if is_check => "Local event discovery is unavailable",
        _ => "Local event deletion is not complete. Repeat the request.",
    };
    Err(error(StatusCode::SERVICE_UNAVAILABLE, message))
}
