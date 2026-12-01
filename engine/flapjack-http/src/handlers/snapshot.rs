//! Stub summary for snapshot.rs.
use super::{internal::prepare_release_import, AppState};
use crate::error_response::json_error;
use crate::extractors::ValidatedIndexName;
use crate::security_audit::{emit_admin_action, Action, Actor, AuditIndexName, Outcome, Target};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use flapjack::index::s3::S3Config;
use std::{path::PathBuf, sync::Arc};
use utoipa::ToSchema;

#[derive(serde::Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotBackend {
    S3,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotCapabilityState {
    NotConfigured,
    /// Configuration is present, but credentials, bucket existence, and
    /// backend reachability have not been verified.
    ConfiguredUnverified,
}

#[derive(serde::Serialize, ToSchema)]
pub struct SnapshotCapabilityResponse {
    backend: SnapshotBackend,
    state: SnapshotCapabilityState,
    #[schema(required)]
    bucket: Option<String>,
}

#[utoipa::path(
    get,
    path = "/internal/snapshots/capability",
    tag = "internal",
    responses(
        (status = 200, description = "Snapshot backend capability", body = SnapshotCapabilityResponse)
    ),
    security(("api_key" = []))
)]
pub async fn snapshot_capability() -> Json<SnapshotCapabilityResponse> {
    let (state, bucket) = match S3Config::from_env() {
        None => (SnapshotCapabilityState::NotConfigured, None),
        Some(config) => (
            SnapshotCapabilityState::ConfiguredUnverified,
            Some(config.bucket_name),
        ),
    };

    Json(SnapshotCapabilityResponse {
        backend: SnapshotBackend::S3,
        state,
        bucket,
    })
}

fn s3_config_or_error(message: &'static str) -> Result<S3Config, Box<Response>> {
    S3Config::from_env().ok_or_else(|| {
        Box::new(json_error(StatusCode::SERVICE_UNAVAILABLE, message).into_response())
    })
}

fn index_path_or_404(state: &AppState, index_name: &str) -> Result<PathBuf, Box<Response>> {
    let index_path = state.manager.base_path.join(index_name);
    if index_path.exists() {
        Ok(index_path)
    } else {
        Err(Box::new(
            json_error(StatusCode::NOT_FOUND, "Index not found").into_response(),
        ))
    }
}

fn internal_error(prefix: &str, error: impl std::fmt::Display) -> Response {
    tracing::error!("{prefix}: {error}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
}

/// Sanitized 500 response that preserves the standard `{message, status}` wire
/// format and adds a stable, enum-bounded `sub_step` tag identifying which
/// internal step of `install_snapshot_bytes` failed. The tag is non-PII (no
/// path / tenant / error-string data) and exists so the failing branch is
/// observable in test output and operator logs without leaking the underlying
/// error prose. `message` MUST remain exactly `"Internal server error"` —
/// downstream tests in `test_snapshot_import_failure_contract.rs` lock this
/// leak-prevention contract.
fn snapshot_install_error(
    prefix: &str,
    step: crate::startup_catchup::SnapshotInstallStep,
    error: impl std::fmt::Display,
) -> Response {
    tracing::error!("{prefix} at step '{}': {error}", step.as_tag());
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({
            "message": "Internal server error",
            "status": StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            "sub_step": step.as_tag(),
        })),
    )
        .into_response()
}

fn snapshot_retention() -> usize {
    std::env::var("FLAPJACK_SNAPSHOT_RETENTION")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(24)
}

fn emit_snapshot_action(validated_index_name: &str, action: Action, outcome: Outcome) {
    let audit_index_name = AuditIndexName::from_validated(validated_index_name);
    emit_admin_action(
        Actor::admin_api_key(),
        action,
        Target::index_snapshot(&audit_index_name),
        outcome,
        None,
    );
}

/// Validates that a user-supplied restore key references the correct index and has proper format.
fn validate_restore_key_override(index_name: &str, key: &str) -> Result<(), Box<Response>> {
    let expected_prefix = format!("snapshots/{index_name}/");
    let Some(file_name) = key.strip_prefix(&expected_prefix) else {
        return Err(Box::new(
            json_error(
                StatusCode::BAD_REQUEST,
                "key must reference a snapshot for the requested index",
            )
            .into_response(),
        ));
    };

    if file_name.is_empty() || file_name.contains('/') || !file_name.ends_with(".tar.gz") {
        return Err(Box::new(
            json_error(
                StatusCode::BAD_REQUEST,
                "key must reference a snapshot for the requested index",
            )
            .into_response(),
        ));
    }

    Ok(())
}

/// Downloads a snapshot payload from S3, using a specific key override or the latest snapshot for the index.
async fn download_restore_payload(
    s3_config: &S3Config,
    index_name: &str,
    key_override: Option<String>,
) -> Result<(String, Vec<u8>), Box<Response>> {
    if let Some(key) = key_override {
        validate_restore_key_override(index_name, &key)?;
        let data = flapjack::index::s3::download_snapshot(s3_config, &key)
            .await
            .map_err(|error| Box::new(internal_error("S3 download failed", error)))?;
        Ok((key, data))
    } else {
        flapjack::index::s3::download_latest_snapshot(s3_config, index_name)
            .await
            .map_err(|error| {
                Box::new(json_error(StatusCode::NOT_FOUND, error.to_string()).into_response())
            })
    }
}

/// Exports an index as a compressed snapshot file returned as a binary download response.
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/export",
    tag = "snapshots",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "Snapshot file", body = Vec<u8>),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn export_snapshot(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
) -> Response {
    let index_path = match index_path_or_404(state.as_ref(), &index_name) {
        Ok(path) => path,
        Err(response) => return *response,
    };

    // Drain and merge-quiesce the persistent writer so the gzip/tar read sees a
    // quiesced generation rather than a mid-commit snapshot. The guard stays held
    // across the blocking read so no replacement writer can commit into the tree
    // while it is being packed.
    let (ha_guard, _ordinary_guard) = if let Some(log) = state.manager.ha_log() {
        match log.snapshot_boundary(&state.manager, &index_name).await {
            Ok((_, guard)) => (Some(guard), None),
            Err(error) => return internal_error("HA checkpoint failed", error),
        }
    } else {
        match state.manager.quiesce_tenant(&index_name).await {
            Ok(guard) => (None, Some(guard)),
            Err(error) => return internal_error("Export quiesce failed", error),
        }
    };

    // Synchronous gzip+tar I/O is moved off the tokio worker pool so it
    // cannot starve sibling async tasks (health checks, task polling) on
    // CPU-constrained runners. Stage 1 RCA:
    // engine/docs/research/jun02_snapshot_flake_stage1.md (defect 1).
    let export_index_name = index_name.clone();
    let export_result = if let Some(guard) = ha_guard {
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            crate::snapshot_byte_ops::export_snapshot_bytes(&index_path, &export_index_name)
        })
        .await
    } else {
        tokio::task::spawn_blocking(move || {
            crate::snapshot_byte_ops::export_snapshot_bytes(&index_path, &export_index_name)
        })
        .await
    };

    match export_result {
        Ok(Ok(bytes)) => {
            let headers = [
                ("Content-Type", "application/gzip"),
                (
                    "Content-Disposition",
                    &format!("attachment; filename=\"{}.tar.gz\"", index_name),
                ),
            ];
            (headers, bytes).into_response()
        }
        Ok(Err(e)) => internal_error("Export failed", e),
        Err(join_error) => internal_error("Export failed (join)", join_error),
    }
}

/// Import index from uploaded snapshot
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/import",
    tag = "snapshots",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = Vec<u8>, description = "Snapshot tar.gz file"),
    responses(
        (status = 200, description = "Import successful", body = serde_json::Value),
        (status = 400, description = "Invalid release transfer metadata"),
        (status = 500, description = "Import failed")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn import_snapshot(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let release_response_headers = match prepare_release_import(&headers, &index_name, &body) {
        Ok(response_headers) => response_headers,
        Err(error) => {
            emit_snapshot_action(&index_name, Action::ImportSnapshot, Outcome::Failure);
            return error.into_response();
        }
    };

    // The destination writer is drained and merge-quiesced before the snapshot
    // is installed; the synchronous gzip+tar decode and directory-rename
    // plumbing then run off the tokio worker pool inside `restore_snapshot_bytes`
    // so they cannot starve sibling async tasks (health checks, task polling) on
    // CPU-constrained runners. Stage 1 RCA:
    // engine/docs/research/jun02_snapshot_flake_stage1.md (defect 1).
    match crate::startup_catchup::restore_snapshot_bytes(&state.manager, &index_name, body.to_vec())
        .await
    {
        Ok(()) => {
            emit_snapshot_action(&index_name, Action::ImportSnapshot, Outcome::Success);
            let success = Json(serde_json::json!({ "status": "imported" }));
            match release_response_headers {
                Some(response_headers) => (response_headers, success).into_response(),
                None => success.into_response(),
            }
        }
        Err((step, error)) => {
            emit_snapshot_action(&index_name, Action::ImportSnapshot, Outcome::Failure);
            snapshot_install_error("Import failed", step, error)
        }
    }
}

/// Uploads an index snapshot to the configured S3 bucket, returning the snapshot key on success.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/snapshot",
    tag = "snapshots",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "Snapshot uploaded to S3", body = serde_json::Value),
        (status = 400, description = "Unsupported snapshot configuration"),
        (status = 403, description = "HA snapshot is not configured for this index"),
        (status = 503, description = "S3 not configured"),
        (status = 404, description = "Index not found"),
        (status = 500, description = "Snapshot upload or retention failed")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn snapshot_to_s3(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
) -> Response {
    if state.manager.ha_log().is_some() {
        return match crate::ha_log::snapshot_to_s3(&state.manager, &index_name).await {
            Ok(value) => Json(value).into_response(),
            Err(
                error @ (flapjack::error::FlapjackError::InvalidDocument(_)
                | flapjack::error::FlapjackError::Forbidden(_)),
            ) => error.into_response(),
            Err(error) => internal_error("HA snapshot failed", error),
        };
    }
    let s3_config = match s3_config_or_error(
        "S3 not configured. Set FLAPJACK_S3_BUCKET and FLAPJACK_S3_REGION.",
    ) {
        Ok(config) => config,
        Err(response) => return *response,
    };
    let index_path = match index_path_or_404(state.as_ref(), &index_name) {
        Ok(path) => path,
        Err(response) => return *response,
    };

    // Drain and merge-quiesce the persistent writer, then run the synchronous
    // gzip+tar export off the async worker pool through the shared byte seam. The
    // guard is held across the read so no replacement writer can race the pack.
    let quiesce = match state.manager.quiesce_tenant(&index_name.to_string()).await {
        Ok(quiesce) => quiesce,
        Err(error) => return internal_error("Export quiesce failed", error),
    };
    let export_index_name = index_name.clone();
    let bytes = match tokio::task::spawn_blocking(move || {
        crate::snapshot_byte_ops::export_snapshot_bytes(&index_path, &export_index_name)
    })
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => return internal_error("Export failed", e),
        Err(join_error) => return internal_error("Export failed (join)", join_error),
    };
    drop(quiesce);

    match flapjack::index::s3::upload_snapshot(&s3_config, &index_name, &bytes).await {
        Ok(key) => {
            if let Err(error) = flapjack::index::s3::enforce_retention(
                &s3_config,
                &index_name,
                snapshot_retention(),
            )
            .await
            {
                return internal_error("S3 retention failed", error);
            }

            Json(serde_json::json!({
                "status": "uploaded",
                "key": key,
                "size_bytes": bytes.len(),
            }))
            .into_response()
        }
        Err(e) => internal_error("S3 upload failed", e),
    }
}

/// Restores an index from an S3 snapshot, downloading and installing the snapshot bytes into the local index directory.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/restore",
    tag = "snapshots",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Restore options with snapshot ID"),
    responses(
        (status = 200, description = "Restore successful", body = serde_json::Value),
        (status = 503, description = "S3 not configured"),
        (status = 404, description = "Snapshot not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn restore_from_s3(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    body: Option<Json<serde_json::Value>>,
) -> Response {
    let s3_config = match s3_config_or_error("S3 not configured") {
        Ok(config) => config,
        Err(response) => return *response,
    };

    let key_override = body.and_then(|b| b.get("key").and_then(|v| v.as_str()).map(String::from));

    let (key, data) = match download_restore_payload(&s3_config, &index_name, key_override).await {
        Ok(payload) => payload,
        Err(response) => {
            emit_snapshot_action(&index_name, Action::RestoreSnapshotFromS3, Outcome::Failure);
            return *response;
        }
    };

    let data_len = data.len();
    // Quiesce the destination writer and run the synchronous install off the
    // async worker pool via the shared restore path.
    match crate::startup_catchup::restore_snapshot_bytes(&state.manager, &index_name, data).await {
        Ok(()) => {
            emit_snapshot_action(&index_name, Action::RestoreSnapshotFromS3, Outcome::Success);
            Json(serde_json::json!({
                "status": "restored",
                "key": key,
                "size_bytes": data_len,
            }))
            .into_response()
        }
        Err((step, error)) => {
            emit_snapshot_action(&index_name, Action::RestoreSnapshotFromS3, Outcome::Failure);
            snapshot_install_error("Restore failed", step, error)
        }
    }
}

/// List available S3 snapshots for an index
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/snapshots",
    tag = "snapshots",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "List of snapshots", body = serde_json::Value),
        (status = 503, description = "S3 not configured")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn list_s3_snapshots(ValidatedIndexName(index_name): ValidatedIndexName) -> Response {
    let s3_config = match s3_config_or_error("S3 not configured") {
        Ok(config) => config,
        Err(response) => return *response,
    };

    match flapjack::index::s3::list_snapshots(&s3_config, &index_name).await {
        Ok(keys) => Json(serde_json::json!({ "snapshots": keys })).into_response(),
        Err(e) => internal_error("List snapshots failed", e),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        export_snapshot, import_snapshot, list_s3_snapshots, snapshot_capability, snapshot_to_s3,
        validate_restore_key_override,
    };
    use crate::handlers::AppState;
    use crate::test_helpers::{
        assert_quiescence_before_publication, assert_retained_channel_closed_delta, body_json,
        quiesced_snapshot_bytes, retained_channel_closed_count, EnvVarRestoreGuard,
        TestStateBuilder, ENV_MUTEX,
    };
    use axum::{
        body::Body,
        http::{HeaderMap, HeaderValue, Request, StatusCode},
        response::Response,
        routing::{get, post},
        Router,
    };
    use flapjack::types::{Document, FieldValue};
    use flapjack_replication::types::{
        RELEASE_TRANSFER_AFTER_SEQ_HEADER, RELEASE_TRANSFER_CONTRACT_HEADER,
        RELEASE_TRANSFER_PAYLOAD_SHA256_HEADER, RELEASE_TRANSFER_SNAPSHOT_SHA256_HEADER,
        RELEASE_TRANSFER_STATUS_HEADER, RELEASE_TRANSFER_TENANT_HEADER,
        RELEASE_TRANSFER_THROUGH_SEQ_HEADER, RELEASE_TRANSFER_TRANSACTION_HEADER,
    };
    use sha2::{Digest, Sha256};
    use std::{collections::HashMap, sync::Arc};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    fn test_document(id: &str, title: &str) -> Document {
        Document {
            id: id.to_string(),
            fields: HashMap::from([("title".to_string(), FieldValue::Text(title.to_string()))]),
        }
    }

    fn assert_document_title(state: &Arc<AppState>, tenant_id: &str, object_id: &str, title: &str) {
        let document = state
            .manager
            .get_document(tenant_id, object_id)
            .unwrap()
            .unwrap_or_else(|| panic!("tenant {tenant_id} must contain document {object_id}"));
        assert_eq!(
            document.fields.get("title"),
            Some(&FieldValue::Text(title.to_string()))
        );
    }

    const RELEASE_IMPORT_PROOF_HEADERS: [&str; 8] = [
        RELEASE_TRANSFER_CONTRACT_HEADER,
        RELEASE_TRANSFER_TENANT_HEADER,
        RELEASE_TRANSFER_TRANSACTION_HEADER,
        RELEASE_TRANSFER_AFTER_SEQ_HEADER,
        RELEASE_TRANSFER_THROUGH_SEQ_HEADER,
        RELEASE_TRANSFER_STATUS_HEADER,
        RELEASE_TRANSFER_PAYLOAD_SHA256_HEADER,
        RELEASE_TRANSFER_SNAPSHOT_SHA256_HEADER,
    ];

    #[derive(Clone, Copy, Debug)]
    enum ReleaseImportDestination {
        Absent,
        Existing,
    }

    async fn release_import_snapshot_bytes() -> (TempDir, Vec<u8>) {
        release_import_snapshot_bytes_for("products").await
    }

    async fn release_import_snapshot_bytes_for(tenant_id: &str) -> (TempDir, Vec<u8>) {
        let source_tmp = TempDir::new().unwrap();
        let source = TestStateBuilder::new(&source_tmp).build_shared();
        source.manager.create_tenant(tenant_id).unwrap();
        source
            .manager
            .add_documents_sync(
                tenant_id,
                vec![test_document("1", "release snapshot source")],
            )
            .await
            .unwrap();
        let snapshot_bytes = quiesced_snapshot_bytes(&source.manager, tenant_id).await;
        (source_tmp, snapshot_bytes)
    }

    async fn release_import_destination(
        kind: ReleaseImportDestination,
    ) -> (TempDir, Arc<AppState>, Router) {
        release_import_destination_for(kind, "products").await
    }

    async fn release_import_destination_for(
        kind: ReleaseImportDestination,
        tenant_id: &str,
    ) -> (TempDir, Arc<AppState>, Router) {
        let destination_tmp = TempDir::new().unwrap();
        let destination = TestStateBuilder::new(&destination_tmp).build_shared();
        match kind {
            ReleaseImportDestination::Absent => {
                assert!(!destination.manager.base_path.join(tenant_id).exists());
            }
            ReleaseImportDestination::Existing => {
                destination.manager.create_tenant(tenant_id).unwrap();
                destination
                    .manager
                    .add_documents_sync(
                        tenant_id,
                        vec![test_document("original", "original destination")],
                    )
                    .await
                    .unwrap();
            }
        }
        let app = Router::new()
            .route("/1/indexes/:indexName/import", post(import_snapshot))
            .with_state(Arc::clone(&destination));
        (destination_tmp, destination, app)
    }

    fn assert_release_import_content(destination: &Arc<AppState>) {
        assert_release_import_content_for(destination, "products");
    }

    fn assert_release_import_content_for(destination: &Arc<AppState>, tenant_id: &str) {
        let restored = destination
            .manager
            .search(tenant_id, "", None, None, 10)
            .unwrap();
        assert_eq!(restored.total, 1);
        assert_document_title(destination, tenant_id, "1", "release snapshot source");
        assert!(destination
            .manager
            .get_document(tenant_id, "original")
            .unwrap()
            .is_none());
    }

    fn assert_release_import_proof(
        headers: &HeaderMap,
        snapshot_digest: &str,
        through_sequence: &str,
    ) {
        assert_release_import_proof_for_tenant(
            headers,
            snapshot_digest,
            through_sequence,
            "products",
        );
    }

    fn assert_release_import_proof_for_tenant(
        headers: &HeaderMap,
        snapshot_digest: &str,
        through_sequence: &str,
        tenant_id: &str,
    ) {
        for (name, expected) in [
            ("x-flapjack-release-transfer", "one-uid-contiguous-v1"),
            ("x-flapjack-release-transfer-tenant", tenant_id),
            (
                "x-flapjack-release-transfer-transaction",
                "release-import-transaction",
            ),
            ("x-flapjack-release-transfer-after-seq", "0"),
            ("x-flapjack-release-transfer-through-seq", through_sequence),
            ("x-flapjack-release-transfer-status", "acknowledged"),
            (
                "x-flapjack-release-transfer-payload-sha256",
                snapshot_digest,
            ),
            (
                "x-flapjack-release-transfer-snapshot-sha256",
                snapshot_digest,
            ),
        ] {
            let values: Vec<_> = headers.get_all(name).iter().collect();
            assert_eq!(values.len(), 1, "{name} must occur exactly once");
            assert_eq!(values[0], expected, "unexpected {name} value");
        }
    }

    fn assert_no_release_import_proof(headers: &HeaderMap) {
        for name in RELEASE_IMPORT_PROOF_HEADERS {
            assert!(
                headers.get_all(name).iter().next().is_none(),
                "response must omit protected release header {name}"
            );
        }
    }

    fn release_import_request(
        snapshot_bytes: Vec<u8>,
        snapshot_digest: &str,
        through_seq: Option<&str>,
    ) -> Request<Body> {
        release_import_stage2_tests::ReleaseImportCase {
            name: "valid release import".to_string(),
            snapshot_bytes,
            headers: release_import_stage2_tests::release_import_headers(
                snapshot_digest,
                through_seq,
            ),
        }
        .request()
    }

    fn release_import_request_for_tenant(
        snapshot_bytes: Vec<u8>,
        snapshot_digest: &str,
        through_seq: Option<&str>,
        tenant_id: &str,
    ) -> Request<Body> {
        let mut request = release_import_request(snapshot_bytes, snapshot_digest, through_seq);
        *request.uri_mut() = format!("/1/indexes/{tenant_id}/import").parse().unwrap();
        request.headers_mut().insert(
            RELEASE_TRANSFER_TENANT_HEADER,
            HeaderValue::from_str(tenant_id).unwrap(),
        );
        request
    }

    mod release_import_stage2_tests {
        use super::*;

        include!("snapshot_release_import_tests.rs");
    }

    // The process-global environment lock must span each asynchronous handler
    // call so another test cannot change S3 configuration mid-request.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn snapshot_capability_unconfigured_returns_exact_closed_contract() {
        let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
        let _bucket = EnvVarRestoreGuard::remove("FLAPJACK_S3_BUCKET");

        let response_body = serde_json::to_value(snapshot_capability().await.0).unwrap();

        assert_eq!(
            response_body,
            serde_json::json!({
                "backend": "s3",
                "state": "not_configured",
                "bucket": null
            })
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn snapshot_capability_configured_unverified_preserves_bucket_without_leaking_configuration(
    ) {
        let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "snapshot-bucket");
        let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "sentinel-region");
        let _endpoint =
            EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", "http://127.0.0.1:9/unreachable");
        let _access_key = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "sentinel-access-key");
        let _secret_key = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "sentinel-secret-key");

        let response_body = serde_json::to_value(snapshot_capability().await.0).unwrap();
        let unconfigured_body = serde_json::json!({
            "backend": "s3",
            "state": "not_configured",
            "bucket": null
        });

        assert_eq!(
            response_body,
            serde_json::json!({
                "backend": "s3",
                "state": "configured_unverified",
                "bucket": "snapshot-bucket"
            })
        );
        assert_ne!(response_body, unconfigured_body);

        let serialized = serde_json::to_string(&response_body).unwrap();
        for sentinel in [
            "sentinel-region",
            "http://127.0.0.1:9/unreachable",
            "sentinel-access-key",
            "sentinel-secret-key",
        ] {
            assert!(
                !serialized.contains(sentinel),
                "capability response leaked configuration value {sentinel}"
            );
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn snapshot_capability_preserves_empty_configured_bucket() {
        let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "");

        let response_body = serde_json::to_value(snapshot_capability().await.0).unwrap();

        assert_eq!(
            response_body,
            serde_json::json!({
                "backend": "s3",
                "state": "configured_unverified",
                "bucket": ""
            })
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn list_s3_snapshots_without_bucket_preserves_exact_service_unavailable_contract() {
        let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
        let _bucket = EnvVarRestoreGuard::remove("FLAPJACK_S3_BUCKET");
        let app = Router::new().route("/1/indexes/:indexName/snapshots", get(list_s3_snapshots));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/1/indexes/products/snapshots")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "message": "S3 not configured",
                "status": 503
            })
        );
    }

    /// TODO: Document export_snapshot_missing_index_returns_json_without_router_error_wrapper.
    #[tokio::test]
    async fn export_snapshot_missing_index_returns_json_without_router_error_wrapper() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        let app = Router::new()
            .route("/1/indexes/:indexName/export", get(export_snapshot))
            .with_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/1/indexes/missing/export")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("application/json"),
            "expected JSON error content-type, got: {content_type}"
        );
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "message": "Index not found",
                "status": 404
            })
        );
    }
    /// TODO: Document import_snapshot_success_returns_json_without_router_error_wrapper.
    #[tokio::test]
    async fn import_snapshot_success_returns_json_without_router_error_wrapper() {
        flapjack::index::write_queue::clear_writer_lifecycle_test_events_for_tenant("products");
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("products").unwrap();
        state
            .manager
            .add_documents_sync(
                "products",
                vec![Document {
                    id: "1".to_string(),
                    fields: HashMap::from([(
                        "title".to_string(),
                        FieldValue::Text("snapshot source".to_string()),
                    )]),
                }],
            )
            .await
            .unwrap();
        let snapshot_bytes = quiesced_snapshot_bytes(&state.manager, "products").await;
        assert_quiescence_before_publication("products", "snapshot_export_read");

        let app = Router::new()
            .route("/1/indexes/:indexName/import", post(import_snapshot))
            .with_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/products/import")
                    .body(Body::from(snapshot_bytes))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("application/json"),
            "expected JSON success content-type, got: {content_type}"
        );
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "status": "imported"
            })
        );
    }

    #[tokio::test]
    async fn import_snapshot_into_absent_tenant_survives_quiesce_fence_repair() {
        flapjack::index::write_queue::clear_writer_lifecycle_test_events_for_tenant("products");
        let source_tmp = TempDir::new().unwrap();
        let source = TestStateBuilder::new(&source_tmp).build_shared();
        source.manager.create_tenant("products").unwrap();
        source
            .manager
            .add_documents_sync(
                "products",
                vec![Document {
                    id: "1".to_string(),
                    fields: HashMap::from([(
                        "title".to_string(),
                        FieldValue::Text("snapshot source".to_string()),
                    )]),
                }],
            )
            .await
            .unwrap();
        let snapshot_bytes = quiesced_snapshot_bytes(&source.manager, "products").await;
        assert_quiescence_before_publication("products", "snapshot_export_read");

        let destination_tmp = TempDir::new().unwrap();
        let destination = TestStateBuilder::new(&destination_tmp).build_shared();
        assert!(
            !destination.manager.base_path.join("products").exists(),
            "destination specimen must begin without a live tenant tree"
        );
        let app = Router::new()
            .route("/1/indexes/:indexName/import", post(import_snapshot))
            .with_state(Arc::clone(&destination));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/products/import")
                    .body(Body::from(snapshot_bytes))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "status": "imported"
            })
        );
        let restored = destination
            .manager
            .search("products", "", None, None, 10)
            .unwrap();
        assert_eq!(restored.total, 1);
        assert_document_title(&destination, "products", "1", "snapshot source");
    }

    #[tokio::test]
    async fn release_import_acknowledges_installed_snapshot() {
        let (_source_tmp, snapshot_bytes) = release_import_snapshot_bytes().await;
        let snapshot_digest = format!("{:x}", Sha256::digest(&snapshot_bytes));
        let (_destination_tmp, destination, app) =
            release_import_destination(ReleaseImportDestination::Absent).await;

        let response = app
            .oneshot(release_import_request(
                snapshot_bytes,
                &snapshot_digest,
                Some("7"),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let response_headers = response.headers().clone();
        assert_eq!(
            body_json(response).await,
            serde_json::json!({ "status": "imported" })
        );
        assert_release_import_content(&destination);
        assert_release_import_proof(&response_headers, &snapshot_digest, "7");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_cancelled_ha_exports_keep_quiesce_until_blocking_copy_finishes() {
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let _env_lock = ENV_MUTEX.lock().unwrap();
        let s3 = MockServer::start().await;
        // Promotion re-reads its claim before applying. A successful PUT must
        // therefore leave the exact bytes available to GET, like the store.
        let stored = Arc::new(std::sync::Mutex::new(HashMap::<String, Vec<u8>>::new()));
        let put_objects = Arc::clone(&stored);
        Mock::given(method("PUT"))
            .respond_with(move |request: &wiremock::Request| {
                let mut objects = put_objects.lock().unwrap();
                let key = request.url.path().to_owned();
                if request.headers.contains_key("if-none-match") && objects.contains_key(&key) {
                    return ResponseTemplate::new(412);
                }
                objects.insert(key, request.body.clone());
                ResponseTemplate::new(200)
            })
            .mount(&s3)
            .await;
        Mock::given(method("GET")).and(wiremock::matchers::query_param("list-type","2"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ListBucketResult><Name>copy-test</Name><IsTruncated>false</IsTruncated></ListBucketResult>"))
            .with_priority(1)
            .mount(&s3).await;
        Mock::given(method("GET"))
            .respond_with(move |request: &wiremock::Request| {
                match stored.lock().unwrap().get(request.url.path()) {
                    Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                    None => ResponseTemplate::new(404),
                }
            })
            .with_priority(2)
            .mount(&s3)
            .await;
        let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "copy-test");
        let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
        let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &s3.uri());
        let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
        let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
        let _identities =
            EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"copy-cancel"}"#);
        for (method_name, route) in [("GET", "export"), ("POST", "snapshot"), ("GET", "internal")] {
            let _prefix = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", route);
            let tmp = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            state.manager.create_tenant("docs").unwrap();
            state
                .manager
                .enable_ha_log(
                    flapjack::index::ha_log::HaLogConfig::from_env()
                        .unwrap()
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(state
                .manager
                .ha_log()
                .unwrap()
                .promote(&state.manager, "docs", 1)
                .await
                .unwrap());
            state
                .manager
                .add_documents_durable("docs", vec![test_document("before", "before")])
                .await
                .unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let entered_tx = std::sync::Mutex::new(Some(entered_tx));
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release = ReleaseOnDrop(Some(release_tx));
            let release_rx = std::sync::Mutex::new(release_rx);
            let _hook = flapjack::index::snapshot::set_ha_copy_hook_for_test(
                state.manager.base_path.join("docs"),
                Arc::new(move || {
                    let _ = entered_tx.lock().unwrap().take().unwrap().send(());
                    release_rx.lock().unwrap().recv().unwrap();
                }),
            );
            let app = Router::new()
                .route("/1/indexes/:indexName/export", get(export_snapshot))
                .route("/1/indexes/:indexName/snapshot", post(snapshot_to_s3))
                .route(
                    "/internal/snapshot/:tenantId",
                    get(crate::handlers::internal::internal_snapshot),
                )
                .with_state(Arc::clone(&state));
            let task = tokio::spawn(
                app.oneshot(
                    Request::builder()
                        .method(method_name)
                        .uri(if route == "internal" {
                            "/internal/snapshot/docs".to_owned()
                        } else {
                            format!("/1/indexes/docs/{route}")
                        })
                        .body(Body::empty())
                        .unwrap(),
                ),
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
                .await
                .unwrap()
                .unwrap();
            task.abort();
            let _ = task.await;
            let target =
                flapjack::index::manager::publication::PublicationTarget::new("docs").unwrap();
            let blocked = flapjack::index::manager::publication::publication_admission_is_fenced(
                &state.manager.base_path,
                &target,
            );
            drop(release);
            let after = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    match state
                        .manager
                        .add_documents("docs", vec![test_document("after", "after")])
                    {
                        Ok(task) => break task,
                        Err(flapjack::FlapjackError::IndexPaused(_)) => {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await
                        }
                        Err(error) => panic!("{error}"),
                    }
                }
            })
            .await
            .unwrap();
            state
                .manager
                .wait_for_write_durable(&after.id)
                .await
                .unwrap();
            state.manager.graceful_shutdown().await;
            assert!(
                blocked,
                "{route}: request cancellation released a still-copying checkpoint"
            );
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn snapshot_to_s3_reopens_write_admission_before_upload_completes() {
        let s3 = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30)))
            .mount(&s3)
            .await;

        let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "snapshot-bucket");
        let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
        let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &s3.uri());
        let _access_key = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "test-access-key");
        let _secret_key = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "test-secret-key");

        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        let tenant_id = "s3_guard_lifetime";
        state.manager.create_tenant(tenant_id).unwrap();
        state
            .manager
            .add_documents_sync(tenant_id, vec![test_document("before", "before snapshot")])
            .await
            .unwrap();

        let app = Router::new()
            .route("/1/indexes/:indexName/snapshot", post(snapshot_to_s3))
            .with_state(Arc::clone(&state));
        let request_task = tokio::spawn(
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/1/indexes/{tenant_id}/snapshot"))
                    .body(Body::empty())
                    .unwrap(),
            ),
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if s3
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| request.method.as_str() == "PUT")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("snapshot upload must begin after local export completes");

        let write_result = state
            .manager
            .add_documents_sync(
                tenant_id,
                vec![test_document("during_upload", "during upload")],
            )
            .await;
        request_task.abort();
        let _ = request_task.await;

        write_result
            .expect("tenant write admission must reopen while the completed snapshot bytes upload");
        assert_document_title(&state, tenant_id, "during_upload", "during upload");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn snapshot_to_s3_returns_500_when_retention_delete_fails() {
        let s3 = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&s3)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>snapshot-bucket</Name>
  <Prefix>snapshots/products/</Prefix>
  <KeyCount>2</KeyCount>
  <MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>snapshots/products/20260731T010000Z.tar.gz</Key>
    <LastModified>2026-07-31T01:00:00.000Z</LastModified>
    <Size>10</Size>
  </Contents>
  <Contents>
    <Key>snapshots/products/20260731T020000Z.tar.gz</Key>
    <LastModified>2026-07-31T02:00:00.000Z</LastModified>
    <Size>10</Size>
  </Contents>
</ListBucketResult>"#,
            ))
            .mount(&s3)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&s3)
            .await;

        let (status, body, requests) = {
            let _env_lock = ENV_MUTEX.lock().expect("env mutex should lock");
            let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "snapshot-bucket");
            let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
            let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &s3.uri());
            let _retention = EnvVarRestoreGuard::set("FLAPJACK_SNAPSHOT_RETENTION", "1");
            let _access_key = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "test-access-key");
            let _secret_key = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "test-secret-key");

            let tmp = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            state.manager.create_tenant("products").unwrap();
            state
                .manager
                .add_documents_sync("products", vec![test_document("before", "before snapshot")])
                .await
                .unwrap();
            let app = Router::new()
                .route("/1/indexes/:indexName/snapshot", post(snapshot_to_s3))
                .with_state(state);

            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/1/indexes/products/snapshot")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = body_json(response).await;
            let requests = s3
                .received_requests()
                .await
                .expect("recorded requests should be available");
            (status, body, requests)
        };
        let put_count = requests
            .iter()
            .filter(|request| request.method.as_str() == "PUT")
            .count();
        let list_requests = requests
            .iter()
            .filter(|request| request.method.as_str() == "GET")
            .collect::<Vec<_>>();
        let delete_requests = requests
            .iter()
            .filter(|request| request.method.as_str() == "DELETE")
            .collect::<Vec<_>>();
        assert_eq!(put_count, 1, "handler should upload exactly one snapshot");
        assert!(
            list_requests.iter().any(|request| request
                .url
                .query_pairs()
                .any(|(name, value)| name == "prefix" && value == "snapshots/products/")),
            "handler should list the products retention prefix, got {:?}",
            list_requests
                .iter()
                .map(|request| request.url.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            delete_requests.len(),
            1,
            "handler should attempt exactly one rejected retention delete, got {:?}",
            delete_requests
                .iter()
                .map(|request| request.url.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            delete_requests[0]
                .url
                .path()
                .ends_with("snapshots/products/20260731T010000Z.tar.gz"),
            "the rejected DELETE should target the oldest products snapshot key, got {}",
            delete_requests[0].url.path()
        );
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            serde_json::json!({
                "message": "Internal server error",
                "status": 500
            })
        );
    }

    #[tokio::test]
    async fn snapshot_restore_into_tenant_with_live_writer_quiesces_before_rename() {
        let tenant_id = "stage4_snapshot_restore_quiesce";
        flapjack::index::write_queue::clear_writer_lifecycle_test_events_for_tenant(tenant_id);
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant(tenant_id).unwrap();
        state
            .manager
            .add_documents_sync(
                tenant_id,
                vec![
                    test_document("restored_one", "restored first"),
                    test_document("restored_two", "restored second"),
                ],
            )
            .await
            .unwrap();
        let snapshot_bytes = quiesced_snapshot_bytes(&state.manager, tenant_id).await;
        assert_quiescence_before_publication(tenant_id, "snapshot_export_read");
        state
            .manager
            .add_documents_sync(
                tenant_id,
                vec![test_document("stale_live_writer", "stale live writer")],
            )
            .await
            .unwrap();
        let merge_wait_before = retained_channel_closed_count(tenant_id);

        let app = Router::new()
            .route("/1/indexes/:indexName/import", post(import_snapshot))
            .with_state(Arc::clone(&state));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/1/indexes/{tenant_id}/import"))
                    .body(Body::from(snapshot_bytes))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "status": "imported"
            })
        );
        assert_retained_channel_closed_delta(
            tenant_id,
            merge_wait_before,
            "snapshot restore must drain and merge-quiesce the destination writer before rename",
        );
        assert_quiescence_before_publication(tenant_id, "snapshot_restore_publication");
        let restored = state.manager.search(tenant_id, "", None, None, 10).unwrap();
        assert_eq!(
            restored.total, 2,
            "snapshot restore must expose exactly the restored generation"
        );
        assert_document_title(&state, tenant_id, "restored_one", "restored first");
        assert_document_title(&state, tenant_id, "restored_two", "restored second");
        assert!(
            state
                .manager
                .get_document(tenant_id, "stale_live_writer")
                .unwrap()
                .is_none(),
            "snapshot restore must remove stale live-writer documents"
        );
    }

    /// TODO: Document import_snapshot_invalid_payload_returns_sanitized_500_message.
    #[tokio::test]
    async fn import_snapshot_invalid_payload_returns_sanitized_500_message() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        let app = Router::new()
            .route("/1/indexes/:indexName/import", post(import_snapshot))
            .with_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/products/import")
                    .body(Body::from("not-a-valid-snapshot".as_bytes().to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_json(response).await;
        let message = body["message"]
            .as_str()
            .expect("expected string message for 500 responses");
        assert_eq!(message, "Internal server error");
        assert_eq!(body["status"], serde_json::json!(500));
        assert!(
            !message.contains("Import failed:"),
            "500 response must not leak internal prefix text: {message}"
        );
        assert!(
            !message.contains("not-a-valid-snapshot"),
            "500 response must not leak backend error details: {message}"
        );
    }

    async fn assert_bad_request_message(response: Response, expected_message: &str) {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await,
            serde_json::json!({
                "message": expected_message,
                "status": 400
            })
        );
    }

    /// TODO: Document restore_key_override_rejects_cross_index_snapshot_keys.
    #[tokio::test]
    async fn restore_key_override_rejects_cross_index_snapshot_keys() {
        let response =
            validate_restore_key_override("products", "snapshots/orders/20260329T120000Z.tar.gz")
                .unwrap_err();

        assert_bad_request_message(
            *response,
            "key must reference a snapshot for the requested index",
        )
        .await;
    }

    /// TODO: Document restore_key_override_accepts_requested_index_snapshot_keys.
    #[test]
    fn restore_key_override_accepts_requested_index_snapshot_keys() {
        assert!(validate_restore_key_override(
            "products",
            "snapshots/products/20260329T120000Z.tar.gz"
        )
        .is_ok());
    }
}
