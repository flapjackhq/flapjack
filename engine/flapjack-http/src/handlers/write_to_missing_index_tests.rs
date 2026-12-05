//! Writes that name an index with no folder answer the missing-index 404 and
//! leave no folder; copy and move from a missing source keep today's answers.
use super::AppState;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::{post, put};
use axum::Router;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/1/indexes/:indexName/rules/clear",
            post(super::rules::clear_rules),
        )
        .route(
            "/1/indexes/:indexName/synonyms/clear",
            post(super::synonyms::clear_synonyms),
        )
        .route(
            "/1/indexes/:indexName/operation",
            post(super::indices::operation_index),
        )
        .route(
            "/1/indexes/:indexName/:model/recommend/rules/batch",
            post(super::recommend_rules::batch_recommend_rules),
        )
        .route(
            "/1/indexes/:indexName/:model/recommend/rules/:objectID",
            put(super::recommend_rules::put_recommend_rule),
        )
        .with_state(state)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn assert_missing_index_answer(status: StatusCode, body: &serde_json::Value, index: &str) {
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        body["message"],
        format!("Index '{index}' does not exist"),
        "{body}"
    );
}

#[tokio::test]
async fn rules_and_synonyms_clear_on_a_name_with_no_index_answer_404_and_leave_no_folder() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
    let app = router(state);

    for (path, index) in [
        ("rules/clear", "never-had-rules"),
        ("synonyms/clear", "never-had-synonyms"),
    ] {
        let (status, body) = send(
            &app,
            "POST",
            &format!("/1/indexes/{index}/{path}"),
            serde_json::json!({}),
        )
        .await;
        assert_missing_index_answer(status, &body, index);
        assert!(
            !tmp.path().join(index).exists(),
            "{path} must not create a folder for {index}"
        );
    }
}

#[tokio::test]
async fn rules_and_synonyms_clear_on_an_existing_empty_index_still_succeed() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
    state.manager.create_tenant("empty-index").unwrap();
    let app = router(state);

    for path in ["rules/clear", "synonyms/clear"] {
        let (status, body) = send(
            &app,
            "POST",
            &format!("/1/indexes/empty-index/{path}"),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert!(body["taskID"].is_u64(), "{path}: {body}");
    }
}

#[tokio::test]
async fn recommend_rules_save_and_batch_on_a_name_with_no_index_answer_404_and_leave_no_folder() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());
    let rule = serde_json::json!({
        "objectID": "rule-1",
        "consequence": {"promote": [{"objectID": "p1", "position": 0}]}
    });

    let (status, body) = send(
        &app,
        "PUT",
        "/1/indexes/no-index-put/related-products/recommend/rules/rule-1",
        rule.clone(),
    )
    .await;
    assert_missing_index_answer(status, &body, "no-index-put");
    assert!(!tmp.path().join("no-index-put").exists());

    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/no-index-batch/related-products/recommend/rules/batch",
        serde_json::json!([rule.clone()]),
    )
    .await;
    assert_missing_index_answer(status, &body, "no-index-batch");
    assert!(!tmp.path().join("no-index-batch").exists());

    state.manager.create_tenant("no-index-batch").unwrap();
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/no-index-batch/related-products/recommend/rules/batch",
        serde_json::json!([rule]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn copy_from_a_name_with_no_index_keeps_its_answer_and_leaves_no_source_folder() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());

    for (source, destination, scope) in [
        ("ghost-unscoped", "copy-dst-unscoped", None),
        (
            "ghost-scoped",
            "copy-dst-scoped",
            Some(serde_json::json!(["settings"])),
        ),
    ] {
        let mut request = serde_json::json!({"operation": "copy", "destination": destination});
        if let Some(scope) = scope {
            request["scope"] = scope;
        }
        let (status, body) = send(
            &app,
            "POST",
            &format!("/1/indexes/{source}/operation"),
            request,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{source}: {body}");
        assert!(body["taskID"].is_u64(), "{source}: {body}");
        assert!(
            !tmp.path().join(source).exists(),
            "copy from {source} must not leave a folder for its source"
        );
        state.manager.create_tenant(source).unwrap();
        assert!(tmp.path().join(source).join("meta.json").is_file());
    }
    // The unscoped copy publishes the empty destination it publishes today.
    assert_eq!(
        state
            .manager
            .search("copy-dst-unscoped", "", None, None, 10)
            .unwrap()
            .documents
            .len(),
        0
    );
}

#[tokio::test]
async fn move_from_a_missing_source_onto_a_missing_destination_leaves_no_folder() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());

    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/ghost-move-src/operation",
        serde_json::json!({"operation": "move", "destination": "ghost-move-dst"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["taskID"].is_u64(), "{body}");
    assert!(!tmp.path().join("ghost-move-src").exists());
    assert!(
        !tmp.path().join("ghost-move-dst").exists(),
        "the move's log row must not create a folder for its destination"
    );
    state.manager.create_tenant("ghost-move-src").unwrap();
    state.manager.create_tenant("ghost-move-dst").unwrap();
}
