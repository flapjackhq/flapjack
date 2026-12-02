//! Full-record null preservation across HTTP mutations and index transfers.
use super::{objects, settings, snapshot, AppState};
use crate::test_helpers::TestStateBuilder;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn router(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route(
                "/1/indexes/:indexName/:objectID",
                get(objects::get_object).put(objects::put_object),
            )
            .route(
                "/1/indexes/:indexName/:objectID/partial",
                post(objects::partial_update_object),
            )
            .route("/1/indexes/:indexName/batch", post(objects::add_documents))
            .route(
                "/1/indexes/:indexName/settings",
                post(settings::set_settings),
            )
            .route(
                "/1/indexes/:indexName/operation",
                post(super::indices::operation_index),
            )
            .route(
                "/1/indexes/:indexName/export",
                get(snapshot::export_snapshot),
            )
            .with_state(state),
    )
}

async fn json_request(app: &Router, method: &str, path: &str, body: Value) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(
        status.is_success(),
        "{path}: {status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn mutation(app: &Router, state: &AppState, method: &str, path: &str, body: Value) {
    let response = json_request(app, method, path, body).await;
    let id = response["taskID"].as_i64().unwrap().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match state.manager.get_task(&id).unwrap().status {
                flapjack::TaskStatus::Succeeded => break,
                flapjack::TaskStatus::Failed(error) => panic!("{path}: {error}"),
                _ => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("mutation must complete");
}

fn record() -> Value {
    let controls: Value =
        serde_json::from_str(include_str!("null_preservation_reference.json")).unwrap();
    let mut value = controls["cases"][0]["actual"].clone();
    value["objectID"] = json!("nulls");
    value
}

async fn assert_record(app: &Router, index: &str, expected: &Value) {
    let actual = json_request(
        app,
        "GET",
        &format!("/1/indexes/{index}/nulls"),
        Value::Null,
    )
    .await;
    assert_eq!(&actual, expected, "full body in {index}");
}

#[tokio::test]
async fn nulls_survive_new_writes_partial_updates_and_batch() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());
    let mut expected = record();
    mutation(
        &app,
        &state,
        "PUT",
        "/1/indexes/source/nulls",
        expected.clone(),
    )
    .await;
    assert_record(&app, "source", &expected).await;
    let patch = json!({"title":null,"nested":{"replacement":null},"values":[null,"c",null]});
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/nulls/partial",
        patch.clone(),
    )
    .await;
    for (k, v) in patch.as_object().unwrap() {
        expected[k] = v.clone();
    }
    assert_record(&app, "source", &expected).await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/batched/batch",
        json!({"requests":[
            {"action":"addObject","body":record()},
            {"action":"partialUpdateObject","body":{"objectID":"nulls","extra":null}}
        ]}),
    )
    .await;
    let mut batched = record();
    batched["extra"] = Value::Null;
    assert_record(&app, "batched", &batched).await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/partial-created/nulls/partial",
        record(),
    )
    .await;
    assert_record(&app, "partial-created", &record()).await;
    json_request(&app, "POST", "/1/indexes/*/batch", json!({"requests":[{"indexName":"multi","action":"addObject","body":record()},{"indexName":"multi","action":"partialUpdateObject","body":{"objectID":"nulls","extra":null}}]})).await;
    assert_record(&app, "multi", &batched).await;
    mutation(
        &app,
        &state,
        "PUT",
        "/1/indexes/atomic/nulls",
        json!({"values":["a",null]}),
    )
    .await;
    let controls: Value =
        serde_json::from_str(include_str!("null_preservation_reference.json")).unwrap();
    for case in controls["atomic"].as_array().unwrap() {
        let mut input = case["input"].clone();
        input["objectID"] = json!("nulls");
        mutation(
            &app,
            &state,
            "POST",
            "/1/indexes/atomic/nulls/partial",
            input,
        )
        .await;
        let mut expected = case["actual"].clone();
        expected["objectID"] = json!("nulls");
        assert_record(&app, "atomic", &expected).await;
    }
}

#[tokio::test]
async fn nulls_survive_single_document_batch_shape() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    state.manager.create_tenant("source").unwrap();
    let app = router(state.clone());
    mutation(&app, &state, "POST", "/1/indexes/source/batch", record()).await;
    assert_record(&app, "source", &record()).await;
}

#[tokio::test]
async fn nulls_survive_replica_copy_move_export_and_restart() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());
    let mut expected = record();
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/batch",
        json!({"requests":[{"action":"addObject","body":expected}]}),
    )
    .await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/settings",
        json!({"replicas":["replica"]}),
    )
    .await;
    assert_record(&app, "replica", &expected).await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/nulls/partial",
        json!({"afterLink":null,"values":[null,2,null]}),
    )
    .await;
    expected["afterLink"] = Value::Null;
    expected["values"] = json!([null, 2, null]);
    assert_record(&app, "replica", &expected).await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/settings",
        json!({"replicas":[]}),
    )
    .await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/source/operation",
        json!({"operation":"copy","destination":"copied"}),
    )
    .await;
    assert_record(&app, "copied", &expected).await;
    mutation(
        &app,
        &state,
        "POST",
        "/1/indexes/copied/operation",
        json!({"operation":"move","destination":"moved"}),
    )
    .await;
    assert_record(&app, "moved", &expected).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/1/indexes/source/export")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let restored = TempDir::new().unwrap();
    let target = TestStateBuilder::new(&restored).build_shared();
    crate::startup_catchup::restore_snapshot_bytes(&target.manager, "source", bytes.to_vec())
        .await
        .unwrap();
    assert_record(&router(target), "source", &expected).await;
    state.manager.graceful_shutdown().await;
    drop(app);
    drop(state);
    let restarted = TestStateBuilder::new(&tmp).build_shared();
    assert_record(&router(restarted), "moved", &expected).await;
}
