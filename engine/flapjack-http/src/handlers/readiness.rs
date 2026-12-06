//! Stub summary for readiness.rs.
use crate::error_response::HandlerError;
use crate::tenant_dirs::durable_tenant_dir_names;
use axum::{extract::State, http::StatusCode, Json};
use std::sync::Arc;

use super::AppState;

fn readiness_service_unavailable() -> HandlerError {
    HandlerError::Custom {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "Service unavailable".to_string(),
    }
}

/// Readiness probe: returns 200 with loaded/expected tenant counts for orchestrators.
pub async fn ready(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, HandlerError> {
    let failed_tasks = state.background_task_health.failed_tasks();
    if !failed_tasks.is_empty() {
        tracing::warn!(tasks = ?failed_tasks, "readiness probe found exited background tasks");
        return Err(readiness_service_unavailable());
    }

    let mut visible_tenants = durable_tenant_dir_names(&state.manager).map_err(|error| {
        tracing::warn!(
            "readiness probe failed to inspect tenant dirs at {:?}: {}",
            state.manager.base_path,
            error
        );
        readiness_service_unavailable()
    })?;

    if state.manager.ha_log().is_some() {
        let mut serving = Vec::new();
        for name in visible_tenants {
            if !super::internal::release_inventory_excludes_ha_copy(&state.manager, &name)
                .map_err(|_| readiness_service_unavailable())?
            {
                serving.push(name);
            }
        }
        visible_tenants = serving;
    }
    let response = || {
        let mut body = serde_json::json!({ "ready": true });
        if let Some(log) = state.manager.ha_log() {
            body["heldIndexes"] = log.held_index_count().into();
        }
        Json(body)
    };
    visible_tenants.sort();
    for index_id in &visible_tenants {
        state.manager.get_or_load(index_id).map_err(|error| {
            tracing::warn!(index_id, %error, "readiness could not load a durable index");
            readiness_service_unavailable()
        })?;
    }
    let Some(first_searchable_tenant) = visible_tenants.first() else {
        return Ok(response());
    };

    state
        .manager
        .search(first_searchable_tenant, "", None, None, 1)
        .map_err(|error| {
            tracing::warn!(
                "readiness probe failed to search tenant {}: {}",
                first_searchable_tenant,
                error
            );
            readiness_service_unavailable()
        })?;

    Ok(response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::TestStateBuilder;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use tempfile::TempDir;
    use tower::ServiceExt;

    /// TODO: Document readiness_response_json.
    async fn readiness_response_json(app: Router) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        (status, json)
    }

    #[tokio::test]
    async fn ready_returns_ready_when_no_visible_tenants_exist() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "ready": true }));
    }

    #[tokio::test]
    async fn ready_returns_unavailable_after_a_background_task_exits() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state
            .background_task_health
            .record_exit_for_test("analytics-flush");
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            serde_json::json!({
                "message": "Service unavailable",
                "status": 503
            })
        );
    }

    #[tokio::test]
    async fn ready_returns_ready_when_first_visible_tenant_is_searchable() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("products").unwrap();
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "ready": true }));
    }

    #[tokio::test]
    async fn storage_ownership_ready_rejects_damaged_index_beside_healthy_index() {
        // A `meta.json` that does not parse, or real files with no
        // `meta.json`, is damage, not an abandoned create: the skip for
        // abandoned folders must not hide it.
        for (index_id, file) in [
            ("zeta", "meta.json"),
            ("personalization_strategy.json", "meta.json"),
            ("yotta", "records.bin"),
        ] {
            let tmp = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            state.manager.create_tenant("alpha").unwrap();
            let damaged = tmp.path().join(index_id);
            std::fs::create_dir(&damaged).unwrap();
            std::fs::write(damaged.join(file), b"invalid").unwrap();
            let app = Router::new()
                .route("/health/ready", get(ready))
                .with_state(state);
            let (status, body) = readiness_response_json(app).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "damaged index {index_id} must not disappear behind healthy alpha: {body}"
            );
        }
    }

    /// Readiness beside a healthy index and a folder holding only `residue`.
    async fn readiness_beside_abandoned_folder(
        residue: &[&str],
    ) -> (StatusCode, serde_json::Value) {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("alpha").unwrap();
        let abandoned = tmp.path().join("zeta");
        std::fs::create_dir(&abandoned).unwrap();
        for name in residue {
            std::fs::write(abandoned.join(name), b"").unwrap();
        }
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);
        let answer = readiness_response_json(app).await;
        assert!(
            !abandoned.join("meta.json").exists(),
            "readiness builds nothing"
        );
        answer
    }

    /// An empty folder left by a creator that died before its index existed
    /// does not make readiness fail: with no create of its name, nothing
    /// would ever clear it.
    #[tokio::test]
    async fn ready_skips_an_empty_abandoned_folder() {
        let (status, body) = readiness_beside_abandoned_folder(&[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// The same for a folder holding only Tantivy's dot residue.
    #[tokio::test]
    async fn ready_skips_a_folder_holding_only_tantivy_residue() {
        let (status, body) =
            readiness_beside_abandoned_folder(&[".tmpA1b2C3", ".tantivy-meta.lock"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// A process killed while a migration import held a replica name leaves
    /// that name's empty folder and no claim. The next process answers ready
    /// before anything creates that name, and a create builds the index there
    /// at once.
    #[tokio::test]
    async fn folder_left_by_a_killed_import_claim_is_created_into_and_ready() {
        let tmp = TempDir::new().unwrap();
        let killed = TestStateBuilder::new(&tmp).build_shared();
        assert!(killed
            .manager
            .claim_index_folder("claimed_replica")
            .unwrap());
        // The claim is never released: its process is gone.
        drop(killed);
        let state = TestStateBuilder::new(&tmp).build_shared();
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(Arc::clone(&state));
        let (status, body) = readiness_response_json(app.clone()).await;
        assert_eq!(status, StatusCode::OK, "before any create: {body}");
        state
            .manager
            .create_tenant("claimed_replica")
            .expect("the next process must create the index at once");
        let (status, body) = readiness_response_json(app).await;
        assert_eq!(status, StatusCode::OK, "after the create: {body}");
    }

    #[tokio::test]
    async fn ready_rejects_legacy_application_directory_beside_an_index() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("zeta").unwrap();
        std::fs::create_dir_all(tmp.path().join("flapjack").join(".dictionaries")).unwrap();
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            serde_json::json!({ "message": "Service unavailable", "status": 503 })
        );
    }

    #[tokio::test]
    async fn ready_rejects_legacy_application_directory_without_an_index() {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        std::fs::create_dir_all(tmp.path().join("flapjack").join(".dictionaries")).unwrap();
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            serde_json::json!({ "message": "Service unavailable", "status": 503 })
        );
    }
    /// TODO: Document ready_returns_canonical_503_when_visible_tenant_discovery_fails.
    #[tokio::test]
    async fn ready_returns_canonical_503_when_visible_tenant_discovery_fails() {
        let tmp = TempDir::new().unwrap();
        let data_file = tmp.path().join("not-a-directory");
        std::fs::write(&data_file, "x").unwrap();
        let base_state = TestStateBuilder::new(&tmp).build();
        let state = Arc::new(AppState {
            manager: flapjack::IndexManager::new(&data_file),
            ..base_state
        });
        let app = Router::new()
            .route("/health/ready", get(ready))
            .with_state(state);

        let (status, body) = readiness_response_json(app).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            serde_json::json!({
                "message": "Service unavailable",
                "status": 503
            }),
            "canonical readiness failures must keep the shared 503 envelope stable"
        );
    }
}
