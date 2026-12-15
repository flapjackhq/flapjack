use super::*;
use serde_json::{json, Value};

async fn call(app: &Router, method: Method, path: &str, body: Value) -> axum::response::Response {
    tokio::time::timeout(
        Duration::from_secs(5),
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header("x-algolia-application-id", "flapjack")
                .header("x-algolia-api-key", "header-test-admin")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn host_fence_refusals_have_false_header_and_no_single_batch_or_metadata_effect() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let keys = Arc::new(KeyStore::load_or_create(root.path(), "header-test-admin"));
    let app = crate::test_helpers::build_test_router_for_state(
        Arc::clone(&state),
        &root,
        Some(keys),
        root.path(),
    );
    // A real successful write proves that the same authenticated route is usable
    // before fencing, rather than making an auth/404 refusal look sufficient.
    let control = call(
        &app,
        Method::POST,
        "/1/indexes/products",
        json!({"objectID":"kept","title":"unchanged"}),
    )
    .await;
    assert!(control.status().is_success());
    assert!(!control.headers().contains_key("x-flapjack-write-ambiguous"));
    let _ = body_json(control).await;
    state.manager.drain_all_write_queues().await.unwrap();
    let settings = body_json(
        call(
            &app,
            Method::GET,
            "/1/indexes/products/settings",
            Value::Null,
        )
        .await,
    )
    .await;
    let tasks = state
        .manager
        .tenant_tasks_snapshot_for_test("products")
        .len();
    let fenced = call(
        &app,
        Method::POST,
        "/internal/release-write-fence/acquire",
        json!({"transactionId":"header-proof"}),
    )
    .await;
    assert_eq!(fenced.status(), StatusCode::OK);
    let _ = body_json(fenced).await;

    let mut answers = Vec::new();
    for (method, path, body) in [
        (
            Method::POST,
            "/1/indexes/products",
            json!({"objectID":"single","title":"blocked"}),
        ),
        (
            Method::POST,
            "/1/indexes/*/batch",
            json!({"requests":[
                {"indexName":"products","action":"addObject","body":{"objectID":"multi-a"}},
                {"indexName":"products","action":"deleteObject","body":{"objectID":"kept"}},
                {"indexName":"other","action":"addObject","body":{"objectID":"multi-b"}}
            ]}),
        ),
        (
            Method::PUT,
            "/1/indexes/products/settings",
            json!({"hitsPerPage":3}),
        ),
    ] {
        let response = call(&app, method, path, body).await;
        answers.push((
            path,
            response.status(),
            response
                .headers()
                .get("x-flapjack-write-ambiguous")
                .cloned(),
            body_json(response).await,
        ));
    }
    state.manager.drain_all_write_queues().await.unwrap();
    assert_eq!(
        state
            .manager
            .tenant_tasks_snapshot_for_test("products")
            .len(),
        tasks
    );
    assert_eq!(
        state
            .manager
            .get_or_load("products")
            .unwrap()
            .reader()
            .searcher()
            .num_docs(),
        1
    );
    assert_eq!(
        state
            .manager
            .get_document("products", "kept")
            .unwrap()
            .unwrap()
            .to_json()["title"],
        "unchanged"
    );
    for id in ["single", "multi-a"] {
        assert!(state
            .manager
            .get_document("products", id)
            .unwrap()
            .is_none());
    }
    assert!(!state.manager.base_path.join("other").exists());
    assert_eq!(
        body_json(
            call(
                &app,
                Method::GET,
                "/1/indexes/products/settings",
                Value::Null
            )
            .await
        )
        .await,
        settings
    );
    state.manager.graceful_shutdown().await;
    // Check all native effects before the new header assertion on the RED path.
    for (path, status, header, body) in answers {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert_eq!(
            body["message"],
            "Mutations are temporarily unavailable during a release upgrade"
        );
        assert_eq!(
            header.as_ref().map(|v| v.as_bytes()),
            Some(b"false".as_slice()),
            "{path}"
        );
    }
}

#[tokio::test]
async fn host_fence_refusal_header_is_absent_when_an_admitted_handler_applied_a_write() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("products").unwrap();
    let manager = Arc::clone(&state.manager);
    let app = Router::new().route(
        "/1/indexes/products",
        post(move || {
            let manager = Arc::clone(&manager);
            async move {
                manager
                    .add_documents_durable(
                        "products",
                        vec![flapjack::Document::from_json(
                            &json!({"objectID":"uncertain","title":"applied"}),
                        )
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                crate::error_response::json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unknown reply after commit",
                )
            }
        }),
    );
    let app = apply_global_mutation_fence(app, state.global_mutation_fence.clone());
    let response = call(&app, Method::POST, "/1/indexes/products", json!({})).await;
    let status = response.status();
    let header = response
        .headers()
        .get("x-flapjack-write-ambiguous")
        .cloned();
    assert!(state
        .manager
        .get_document("products", "uncertain")
        .unwrap()
        .is_some());
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        header.is_none(),
        "an applied write must never be marked not applied"
    );
}
