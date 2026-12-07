//! Index deletion is not a record delete, including inside a grouped batch.
use super::*;
use crate::{
    auth::AuthenticatedAppId,
    test_helpers::{body_json, TestStateBuilder},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Extension, Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

const MESSAGE: &str = "Batch action 'delete' deletes an index and is not supported; use DELETE /1/indexes/{indexName}";

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/1/indexes/:indexName/batch",
            post(super::super::add_documents),
        )
        .layer(Extension(AuthenticatedAppId("batch-delete-test".into())))
        .with_state(state)
}

async fn seed(state: &Arc<AppState>, index: &str) {
    state.manager.create_tenant(index).unwrap();
    state
        .manager
        .add_documents_sync(
            index,
            [
                json!({"objectID":"A","title":"keep A"}),
                json!({"objectID":"B","title":"keep B"}),
            ]
            .iter()
            .map(|body| Document::from_json(body).unwrap())
            .collect(),
        )
        .await
        .unwrap();
}

async fn send(app: Router, index: &str, requests: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/1/indexes/{index}/batch"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"requests":requests}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

#[tokio::test]
async fn batch_index_delete_never_becomes_record_delete() {
    for multi in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        seed(&state, "records").await;
        let mut operation = json!({"action":"delete","body":{"objectID":"A"}});
        if multi {
            operation["indexName"] = json!("records");
        }
        let (status, body) = send(
            app(state.clone()),
            if multi { "*" } else { "records" },
            json!([operation]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, json!({"message":MESSAGE,"status":400}));
        for id in ["A", "B"] {
            assert!(
                state.manager.get_document("records", id).unwrap().is_some(),
                "{id} must be untouched"
            );
        }
        assert!(tmp.path().join("records").exists());
    }
}

#[tokio::test]
async fn batch_index_delete_missing_or_empty_body_names_the_supported_endpoint() {
    for multi in [false, true] {
        for body in [None, Some(json!({}))] {
            let tmp = tempfile::tempdir().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            let mut operation = json!({"action":"delete"});
            if let Some(body) = body {
                operation["body"] = body;
            }
            if multi {
                operation["indexName"] = json!("not-created");
            }
            let (status, answer) = send(
                app(state.clone()),
                if multi { "*" } else { "not-created" },
                json!([operation]),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
            assert_eq!(answer, json!({"message":MESSAGE,"status":400}));
            assert!(
                !tmp.path().join("not-created").exists(),
                "refusal must precede index creation"
            );
        }
    }
}

#[tokio::test]
async fn batch_index_delete_refuses_every_group_before_any_prefix_is_written() {
    let tmp = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed(&state, "first").await;
    seed(&state, "second").await;
    let (status,body)=send(app(state.clone()),"*",json!([
        {"indexName":"first","action":"addObject","body":{"objectID":"new","title":"must not write"}},
        {"indexName":"second","action":"delete","body":{"objectID":"A"}}
    ])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, json!({"message":MESSAGE,"status":400}));
    assert!(state
        .manager
        .get_document("first", "new")
        .unwrap()
        .is_none());
    for index in ["first", "second"] {
        for id in ["A", "B"] {
            assert!(
                state.manager.get_document(index, id).unwrap().is_some(),
                "{index}/{id}"
            );
        }
    }
}

#[tokio::test]
async fn batch_delete_object_still_removes_one_record_and_publishes() {
    let tmp = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    seed(&state, "records").await;
    let (status, body) = send(
        app(state.clone()),
        "records",
        json!([{"action":"deleteObject","body":{"objectID":"A"}}]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["taskID"].as_i64().unwrap().to_string();
    state.manager.wait_for_write_durable(&id).await.unwrap();
    assert_eq!(
        state.manager.get_task(&id).unwrap().status,
        flapjack::types::TaskStatus::Succeeded
    );
    assert!(state
        .manager
        .get_document("records", "A")
        .unwrap()
        .is_none());
    assert!(state
        .manager
        .get_document("records", "B")
        .unwrap()
        .is_some());
}

#[test]
fn batch_index_delete_is_not_adopted_as_record_delete_metadata() {
    assert!(
        retry_metadata(json!({"requests":[{"action":"delete","body":{"objectID":"A"}}]})).is_none()
    );
}
