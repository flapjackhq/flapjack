//! Real admission/compensation paths for the round-two write reply contract.
use super::id_identity::persistent_store;
use super::*;
use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
use flapjack::index::manager::replacement_overlay_test_support::hold_http_queue;
use serde_json::{json, Value};
use std::time::Duration;

async fn ha_fixture() -> (
    TempDir,
    wiremock::MockServer,
    Vec<EnvVarRestoreGuard>,
    Arc<AppState>,
    Router,
) {
    let store = persistent_store().await;
    let guards = vec![
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "ids-log"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &store.uri()),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set(
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"first":"round2-first","later":"round2-later"}"#,
        ),
    ];
    let root = TempDir::new().unwrap();
    let state = make_write_guard_state(&root);
    for name in ["first", "later"] {
        state.manager.create_tenant(name).unwrap();
    }
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    for name in ["first", "later"] {
        assert!(state
            .manager
            .ha_log()
            .unwrap()
            .promote(&state.manager, name, 1)
            .await
            .unwrap());
    }
    // Exercise the real HTTP handler and admission deadline, without the
    // outer timer racing the reservation timer to hide the broken branch.
    let router = crate::router::app_id_layer(
        Router::new()
            .route(
                "/1/indexes/:indexName/batch",
                post(crate::handlers::add_documents),
            )
            .with_state(state.clone()),
    );
    for name in ["first", "later"] {
        let response = batch_response(
            &router,
            name,
            json!({"requests":[
                {"action":"addObject","body":{"objectID":"counter","value":0}}
            ]}),
        )
        .await;
        let status = response.status();
        let body = crate::test_helpers::body_json(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    (root, store, guards, state, router)
}

async fn batch_response(router: &Router, index: &str, body: Value) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/1/indexes/{index}/batch"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn round2_committed_prefix_then_reservation_refusal_is_ambiguous() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _store, _guards, state, router) = ha_fixture().await;
    let hold = hold_http_queue(&state.manager, "later", true);
    let before = state.manager.tenant_tasks_snapshot_for_test("first");
    let before_later = state.manager.tenant_tasks_snapshot_for_test("later").len();
    let response = batch_response(&router, "*", json!({"requests":[
        {"indexName":"first","action":"partialUpdateObject","body":{"objectID":"counter","value":{"_operation":"Increment","value":1}}},
        {"indexName":"later","action":"addObject","body":{"objectID":"never","value":1}}
    ]})).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let committed = state
        .manager
        .tenant_tasks_snapshot_for_test("first")
        .into_iter()
        .find(|task| !before.iter().any(|old| old.id == task.id))
        .unwrap();
    let first = state
        .manager
        .get_document("first", "counter")
        .unwrap()
        .unwrap()
        .to_json();
    let later = state.manager.get_document("later", "never").unwrap();
    let after_later = state.manager.tenant_tasks_snapshot_for_test("later").len();
    drop(hold);
    state.manager.graceful_shutdown().await;
    drop(_guards);
    drop(_env);
    assert_eq!(
        first["value"], 1,
        "the committed increment must be present exactly once"
    );
    assert!(later.is_none());
    assert_eq!(after_later, before_later, "refused group acquired a task");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        headers
            .get("x-flapjack-write-ambiguous")
            .and_then(|v| v.to_str().ok()),
        Some("true"),
        "{body}"
    );
    assert!(
        headers.get("retry-after").is_none(),
        "a committed prefix must never invite a resend"
    );
    assert_eq!(body["taskID"], committed.numeric_id);
    assert_eq!(
        body["committedTaskIDs"],
        json!({"first":committed.numeric_id})
    );
    assert_eq!(body["message"], "Earlier index groups committed; later group was refused: Write acknowledgment timed out, retry later. Nothing of the refused group was admitted; inspect committedTaskIDs. Do not resend the whole batch.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn round2_real_reservation_refusal_is_retry_safe_without_a_task() {
    assert_real_reservation_refusal().await;
}

#[allow(clippy::await_holding_lock)]
pub(crate) async fn assert_real_reservation_refusal() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _store, _guards, state, router) = ha_fixture().await;
    let hold = hold_http_queue(&state.manager, "later", true);
    let before = state.manager.tenant_tasks_snapshot_for_test("later").len();
    let response = batch_response(
        &router,
        "later",
        json!({"requests":[
            {"action":"addObject","body":{"objectID":"never","value":1}}
        ]}),
    )
    .await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let applied = state.manager.get_document("later", "never").unwrap();
    let after = state.manager.tenant_tasks_snapshot_for_test("later").len();
    drop(hold);
    state.manager.graceful_shutdown().await;
    drop(_guards);
    drop(_env);
    assert!(applied.is_none());
    assert_eq!(after, before);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert!(
        headers.get("x-flapjack-write-ambiguous").is_none(),
        "{body}"
    );
    assert_eq!(
        body,
        json!({"message":"Write acknowledgment timed out, retry later","status":503})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn round2_compensated_stop_keeps_task_and_retry_safe_reply() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "0");
    let root = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root)
        .with_analytics()
        .build_shared();
    state.manager.create_tenant("stopped").unwrap();
    state
        .manager
        .add_documents_durable(
            "stopped",
            vec![Document::from_json(&json!({"objectID":"kept","value":1})).unwrap()],
        )
        .await
        .unwrap();
    let baseline = state.manager.tenant_tasks_snapshot_for_test("stopped");
    let mut hold = hold_http_queue(&state.manager, "stopped", false);
    let router = crate::router::app_id_layer(
        Router::new()
            .route(
                "/1/indexes/:indexName/:objectID",
                axum::routing::delete(crate::handlers::delete_object),
            )
            .with_state(state.clone()),
    );
    let request = tokio::spawn(async move {
        flapjack::IndexManager::with_durable_write_timeout_for_test(
            Duration::from_secs(2),
            router.oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/1/indexes/stopped/kept")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
    });
    let task = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(task) = state
                .manager
                .tenant_tasks_snapshot_for_test("stopped")
                .into_iter()
                .find(|task| !baseline.iter().any(|old| old.id == task.id))
            {
                break task;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    hold.stop_unapplied_worker();
    let response = tokio::time::timeout(Duration::from_secs(3), request)
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    assert_eq!(
        state
            .manager
            .get_document("stopped", "kept")
            .unwrap()
            .unwrap()
            .to_json()["value"],
        1
    );
    drop(hold);
    let reader =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    for path in [
        format!("/1/task/{}", task.numeric_id),
        format!("/1/indexes/stopped/task/{}", task.numeric_id),
    ] {
        let reply = reader
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let poll_status = reply.status();
        let poll_body = crate::test_helpers::body_json(reply).await;
        assert_eq!(
            poll_status,
            StatusCode::BAD_REQUEST,
            "compensated task must finish: {poll_body}"
        );
        assert_eq!(poll_body["code"], "task_failed");
    }
    state.manager.graceful_shutdown().await;
    drop(state);
    let reopened = flapjack::IndexManager::new(root.path());
    assert_eq!(
        reopened
            .get_document("stopped", "kept")
            .unwrap()
            .unwrap()
            .to_json()["value"],
        1,
        "compensated delete replayed on restart"
    );
    reopened.graceful_shutdown().await;
    drop(_ha);
    drop(_env);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert!(headers.get("x-flapjack-write-ambiguous").is_none());
    assert_eq!(body["taskID"], task.numeric_id);
    assert_eq!(
        body["message"],
        "Write acknowledgment timed out, retry later"
    );
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn round2_committed_prefix_then_validation_error_is_also_ambiguous() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (root, _store, _guards, state, router) = ha_fixture().await;
    flapjack::index::settings::IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "test".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    }
    .save(root.path().join("later/settings.json"))
    .unwrap();
    state.manager.invalidate_settings_cache("later");
    let response=batch_response(&router,"*",json!({"requests":[
        {"indexName":"first","action":"partialUpdateObject","body":{"objectID":"counter","value":{"_operation":"Increment","value":1}}},
        {"indexName":"later","action":"addObject","body":{"objectID":"never","_vectors":{"test":[1.0,2.0]}}}
    ]})).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let first = state
        .manager
        .get_document("first", "counter")
        .unwrap()
        .unwrap()
        .to_json();
    assert!(state
        .manager
        .get_document("later", "never")
        .unwrap()
        .is_none());
    state.manager.graceful_shutdown().await;
    drop(_guards);
    drop(_env);
    assert_eq!(first["value"], 1);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers.get("x-flapjack-write-ambiguous").unwrap(), "true");
    assert!(headers.get("retry-after").is_none());
    assert!(body["taskID"].is_i64());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn committed_prefix_preserves_ha_refusal_message() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _store, _guards, state, router) = ha_fixture().await;
    let response = batch_response(&router, "*", json!({"requests":[
        {"indexName":"first","action":"partialUpdateObject","body":{"objectID":"counter","value":{"_operation":"Increment","value":1}}},
        {"indexName":"later","action":"clear"}
    ]})).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let a = state
        .manager
        .get_document("first", "counter")
        .unwrap()
        .unwrap()
        .to_json();
    let b = state.manager.get_document("later", "counter").unwrap();
    state.manager.graceful_shutdown().await;
    drop(_guards);
    drop(_env);
    assert_eq!(a["value"], 1, "{status}: {body}");
    assert!(b.is_some(), "refused clear must leave B intact");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers.get("x-flapjack-write-ambiguous").unwrap(), "true");
    assert!(headers.get("retry-after").is_none());
    assert_eq!(body["message"], format!(
        "Earlier index groups committed; later group was refused: {}. Nothing of the refused group was admitted; inspect committedTaskIDs. Do not resend the whole batch.",
        FlapjackError::HaOperationRefused.api_message()));
}

#[tokio::test]
async fn compensated_later_group_retains_its_own_task_for_terminal_reconciliation() {
    use axum::response::IntoResponse;
    let prefix = std::collections::HashMap::from([("first".to_string(), 11)]);
    let response = AddDocumentsError::durable_commit_failed(99, FlapjackError::WriteNotApplied)
        .after_committed_prefix(Some(11), &prefix)
        .into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("x-flapjack-write-ambiguous")
            .unwrap(),
        "true"
    );
    assert!(response.headers().get("retry-after").is_none());
    let body = crate::test_helpers::body_json(response).await;
    assert_eq!(
        body["taskID"], 99,
        "the later task must finish; the prefix's already-published task cannot stand in for it"
    );
    assert_eq!(body["committedTaskIDs"], json!({"first":11}));
    assert_eq!(body["message"], "Earlier index groups committed; later group returned: Write acknowledgment timed out, retry later. Whole-batch outcome is unknown; inspect taskID and committedTaskIDs.");
}

#[path = "task_rejection_count_tests.rs"]
mod task_rejection_count_tests;
