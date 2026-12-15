//! Stub summary for engine/flapjack-http/src/handlers/objects_tests.rs.
use super::*;
use axum::http::StatusCode;

// ── is_operation ──

#[test]
fn is_operation_true() {
    let v = serde_json::json!({"_operation": "Increment", "value": 1});
    assert!(is_operation(&v));
}

#[test]
fn is_operation_false_no_key() {
    let v = serde_json::json!({"name": "Alice"});
    assert!(!is_operation(&v));
}

#[test]
fn is_operation_false_not_object() {
    assert!(!is_operation(&serde_json::json!("hello")));
    assert!(!is_operation(&serde_json::json!(42)));
    assert!(!is_operation(&serde_json::json!(null)));
}

// ── apply_operation: Increment ──

#[test]
fn increment_integer() {
    let existing = Some(FieldValue::Integer(10));
    let result = apply_operation(existing.as_ref(), "Increment", &serde_json::json!(5));
    assert_eq!(result, Some(FieldValue::Integer(15)));
}

#[test]
fn increment_float() {
    let existing = Some(FieldValue::Float(1.5));
    let result = apply_operation(existing.as_ref(), "Increment", &serde_json::json!(0.5));
    assert_eq!(result, Some(FieldValue::Float(2.0)));
}

#[test]
fn increment_missing_field_integer() {
    let result = apply_operation(None, "Increment", &serde_json::json!(7));
    assert_eq!(result, Some(FieldValue::Integer(7)));
}

#[test]
fn increment_missing_field_float() {
    let result = apply_operation(None, "Increment", &serde_json::json!(2.5));
    assert_eq!(result, Some(FieldValue::Float(2.5)));
}

#[test]
fn increment_from_alias() {
    let existing = Some(FieldValue::Integer(3));
    let result = apply_operation(existing.as_ref(), "IncrementFrom", &serde_json::json!(10));
    assert_eq!(result, Some(FieldValue::Integer(13)));
}

// ── apply_operation: Decrement ──

#[test]
fn decrement_integer() {
    let existing = Some(FieldValue::Integer(10));
    let result = apply_operation(existing.as_ref(), "Decrement", &serde_json::json!(3));
    assert_eq!(result, Some(FieldValue::Integer(7)));
}

#[test]
fn decrement_float() {
    let existing = Some(FieldValue::Float(5.0));
    let result = apply_operation(existing.as_ref(), "Decrement", &serde_json::json!(1.5));
    assert_eq!(result, Some(FieldValue::Float(3.5)));
}

#[test]
fn decrement_missing_field() {
    let result = apply_operation(None, "Decrement", &serde_json::json!(4));
    assert_eq!(result, Some(FieldValue::Integer(-4)));
}

// ── apply_operation: Add ──

#[test]
fn add_to_existing_array() {
    let existing = Some(FieldValue::Array(vec![FieldValue::Text("a".into())]));
    let result = apply_operation(existing.as_ref(), "Add", &serde_json::json!("b"));
    let arr = match result {
        Some(FieldValue::Array(arr)) => arr,
        _ => panic!("expected array"),
    };
    assert_eq!(
        arr,
        vec![FieldValue::Text("a".into()), FieldValue::Text("b".into())]
    );
}

#[test]
fn add_to_none_creates_array() {
    let result = apply_operation(None, "Add", &serde_json::json!("x"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr, vec![FieldValue::Text("x".into())]);
        }
        _ => panic!("expected array"),
    }
}

#[test]
fn add_to_non_array_wraps() {
    let existing = Some(FieldValue::Text("old".into()));
    let result = apply_operation(existing.as_ref(), "Add", &serde_json::json!("new"));
    let arr = match result {
        Some(FieldValue::Array(arr)) => arr,
        _ => panic!("expected array"),
    };
    assert_eq!(
        arr,
        vec![
            FieldValue::Text("old".into()),
            FieldValue::Text("new".into())
        ]
    );
}

// ── apply_operation: Remove ──

/// Verify that the `Remove` operation filters the matching element from an existing array, leaving the remaining elements intact.
#[test]
fn remove_from_array() {
    let existing = Some(FieldValue::Array(vec![
        FieldValue::Text("a".into()),
        FieldValue::Text("b".into()),
        FieldValue::Text("c".into()),
    ]));
    let result = apply_operation(existing.as_ref(), "Remove", &serde_json::json!("b"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr.len(), 2);
            assert_eq!(arr[0], FieldValue::Text("a".into()));
            assert_eq!(arr[1], FieldValue::Text("c".into()));
        }
        _ => panic!("expected array"),
    }
}

#[test]
fn remove_nonexistent_item() {
    let existing = Some(FieldValue::Array(vec![FieldValue::Text("a".into())]));
    let result = apply_operation(existing.as_ref(), "Remove", &serde_json::json!("z"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr, vec![FieldValue::Text("a".into())]);
        }
        _ => panic!("expected array"),
    }
}

#[test]
fn remove_from_non_array_returns_existing() {
    let existing = Some(FieldValue::Text("hello".into()));
    let result = apply_operation(existing.as_ref(), "Remove", &serde_json::json!("x"));
    assert_eq!(result, Some(FieldValue::Text("hello".into())));
}

// ── apply_operation: AddUnique ──

#[test]
fn add_unique_new_item() {
    let existing = Some(FieldValue::Array(vec![FieldValue::Text("a".into())]));
    let result = apply_operation(existing.as_ref(), "AddUnique", &serde_json::json!("b"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(
                arr,
                vec![FieldValue::Text("a".into()), FieldValue::Text("b".into())]
            );
        }
        _ => panic!("expected array"),
    }
}

#[test]
fn add_unique_duplicate_item() {
    let existing = Some(FieldValue::Array(vec![FieldValue::Text("a".into())]));
    let result = apply_operation(existing.as_ref(), "AddUnique", &serde_json::json!("a"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr, vec![FieldValue::Text("a".into())]);
        }
        _ => panic!("expected array"),
    }
}

#[test]
fn add_unique_to_none() {
    let result = apply_operation(None, "AddUnique", &serde_json::json!("x"));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr, vec![FieldValue::Text("x".into())]);
        }
        _ => panic!("expected array"),
    }
}

// ── apply_operation: edge cases ──

#[test]
fn unknown_operation_returns_none() {
    let result = apply_operation(None, "FooBar", &serde_json::json!(1));
    assert_eq!(result, None);
}

#[test]
fn increment_negative_delta() {
    let existing = Some(FieldValue::Integer(10));
    let result = apply_operation(existing.as_ref(), "Increment", &serde_json::json!(-3));
    assert_eq!(result, Some(FieldValue::Integer(7)));
}

#[test]
fn decrement_from_alias() {
    let existing = Some(FieldValue::Integer(10));
    let result = apply_operation(existing.as_ref(), "DecrementFrom", &serde_json::json!(4));
    assert_eq!(result, Some(FieldValue::Integer(6)));
}

#[test]
fn increment_set_alias() {
    let existing = Some(FieldValue::Integer(5));
    let result = apply_operation(existing.as_ref(), "IncrementSet", &serde_json::json!(2));
    assert_eq!(result, Some(FieldValue::Integer(7)));
}

#[test]
fn remove_from_empty_array() {
    let existing = Some(FieldValue::Array(vec![]));
    let result = apply_operation(existing.as_ref(), "Remove", &serde_json::json!("a"));
    match result {
        Some(FieldValue::Array(arr)) => assert!(arr.is_empty()),
        _ => panic!("expected empty array"),
    }
}

#[test]
fn add_unique_integer_dedup() {
    let existing = Some(FieldValue::Array(vec![FieldValue::Integer(42)]));
    let result = apply_operation(existing.as_ref(), "AddUnique", &serde_json::json!(42));
    match result {
        Some(FieldValue::Array(arr)) => {
            assert_eq!(arr, vec![FieldValue::Integer(42)]);
        }
        _ => panic!("expected array"),
    }
}

// ── Write handler guard (pause) tests ──────────────────────────────

use axum::body::Body;
use axum::http::Request;
use axum::routing::{delete, get, post, put};
use axum::Router;
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "objects_id_identity_tests.rs"]
mod id_identity;

#[path = "write_timeout_review_tests.rs"]
pub(crate) mod write_timeout_review_tests;

#[path = "write_timeout_prefix_tests.rs"]
mod write_timeout_prefix_tests;

mod batch_request_order {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::atomic::Ordering;

    fn scenario(case: &str) -> (Option<Value>, Vec<Value>, Option<Value>) {
        let op = |action: &str, body: Value| json!({"action":action,"body":body});
        match case {
            "a" => (
                None,
                vec![
                    op("addObject", json!({"x":1})),
                    op("deleteObject", json!({})),
                ],
                None,
            ),
            "b" => (
                Some(json!({"old":1})),
                vec![
                    op("deleteObject", json!({})),
                    op("addObject", json!({"fresh":1})),
                ],
                Some(json!({"fresh":1})),
            ),
            "c" => (
                None,
                vec![
                    op("addObject", json!({"v":1})),
                    op("addObject", json!({"v":2})),
                ],
                Some(json!({"v":2})),
            ),
            "d" => (
                None,
                vec![
                    op("addObject", json!({"x":1})),
                    op("partialUpdateObject", json!({"y":2})),
                ],
                Some(json!({"x":1,"y":2})),
            ),
            "e" => (
                None,
                vec![
                    op("partialUpdateObject", json!({"a":1})),
                    op("partialUpdateObject", json!({"b":2})),
                ],
                Some(json!({"a":1,"b":2})),
            ),
            "f" => (
                Some(json!({"count":10})),
                vec![
                    op(
                        "partialUpdateObject",
                        json!({"count":{"_operation":"Increment","value":2}}),
                    ),
                    op(
                        "partialUpdateObject",
                        json!({"count":{"_operation":"Increment","value":3}}),
                    ),
                ],
                Some(json!({"count":15})),
            ),
            "g" => (
                None,
                vec![
                    op("updateObject", json!({"full":1})),
                    op("partialUpdateObject", json!({"y":2})),
                ],
                Some(json!({"full":1,"y":2})),
            ),
            "h" => (
                None,
                vec![
                    op("partialUpdateObject", json!({"y":2})),
                    op("updateObject", json!({"full":1})),
                ],
                Some(json!({"full":1})),
            ),
            "i" => (
                None,
                vec![
                    op("addObject", json!({"x":1})),
                    op("partialUpdateObjectNoCreate", json!({"y":2})),
                ],
                Some(json!({"x":1,"y":2})),
            ),
            "j" => (
                Some(json!({"old":1})),
                vec![
                    op("deleteObject", json!({})),
                    op("partialUpdateObject", json!({"y":2})),
                ],
                Some(json!({"y":2})),
            ),
            "k" => (
                None,
                vec![
                    op("addObject", json!({"same":"body"})),
                    op("addObject", json!({"same":"body"})),
                ],
                Some(json!({"same":"body"})),
            ),
            _ => unreachable!(),
        }
    }

    fn app(state: Arc<AppState>) -> Router {
        crate::router::app_id_layer(
            Router::new()
                .route(
                    "/1/indexes/:indexName/batch",
                    axum::routing::post(super::add_documents),
                )
                .route("/1/indexes/:indexName/:objectID", get(super::get_object))
                .route(
                    "/1/indexes/:indexName",
                    get(crate::handlers::search::search_get),
                )
                .with_state(state),
        )
    }

    async fn post(app: &Router, path: &str, body: Value) -> Value {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        crate::test_helpers::body_json(response).await
    }

    async fn read(app: &Router, path: &str) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        (
            response.status(),
            crate::test_helpers::body_json(response).await,
        )
    }

    fn usage(state: &AppState) -> (u64, u64) {
        state
            .usage_counters
            .get("ordered")
            .map(|entry| {
                (
                    entry.documents_indexed_total.load(Ordering::Relaxed),
                    entry.documents_deleted_total.load(Ordering::Relaxed),
                )
            })
            .unwrap_or_default()
    }

    fn assert_named_record(
        expected: Option<Value>,
        multi: bool,
        search: &Value,
        status: StatusCode,
        document: &Value,
        response: &Value,
    ) {
        assert_eq!(
            search["nbHits"],
            if expected.is_some() { 1 } else { 0 },
            "one final effect per objectID"
        );
        match expected {
            Some(expected) => {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(document, &expected);
            }
            None => assert_eq!(status, StatusCode::NOT_FOUND),
        }
        assert_eq!(
            response["objectIDs"],
            if multi {
                json!(["A", "A", "B"])
            } else {
                json!(["A", "A"])
            }
        );
    }

    fn prepare_operations(operations: &mut Vec<Value>, case: &str, multi: bool) {
        for operation in operations.iter_mut() {
            if case != "k" {
                operation["body"]["objectID"] = json!("A");
            }
            if multi {
                operation["indexName"] = json!("ordered");
            }
        }
        if multi {
            operations.insert(1, json!({"indexName":"other","action":"addObject","body":{"objectID":"B","sentinel":true}}));
        }
    }

    async fn run(case: &str, multi: bool) {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = app(state.clone());
        let (seed, mut operations, expected) = scenario(case);
        if let Some(mut seed) = seed {
            seed["objectID"] = json!("A");
            post(
                &app,
                "/1/indexes/ordered/batch",
                json!({"requests":[{"action":"addObject","body":seed}]}),
            )
            .await;
        }
        let before = usage(&state);
        let delete_count = operations
            .iter()
            .filter(|op| op["action"] == "deleteObject")
            .count() as u64;
        prepare_operations(&mut operations, case, multi);
        let path = if multi {
            "/1/indexes/*/batch"
        } else {
            "/1/indexes/ordered/batch"
        };
        let response = post(&app, path, json!({"requests":operations})).await;
        let (_, search) = read(&app, "/1/indexes/ordered?hitsPerPage=10").await;
        let (status, mut document) = read(&app, "/1/indexes/ordered/A").await;
        if let Some(object) = document.as_object_mut() {
            object.remove("objectID");
        }
        let after = usage(&state);
        eprintln!(
            "BATCH_ORDER_RESULT {}",
            json!({"case":case,"multi":multi,"count":search["nbHits"],"hits":search["hits"],"status":status.as_u16(),"document":document,"objectIDs":response["objectIDs"],"indexed":after.0-before.0,"deleted":after.1-before.1})
        );
        let ids = response["objectIDs"].as_array().unwrap();
        if case == "k" {
            assert_eq!(search["nbHits"], 2);
            assert_ne!(
                ids[0], ids[1],
                "anonymous records need distinct IDs within the request"
            );
            // Retrying the same envelope must retain Flapjack's stable IDs.
            let replay = post(&app, path, json!({"requests":operations})).await;
            assert_eq!(replay["objectIDs"], response["objectIDs"]);
            let (_, stored) = read(&app, "/1/indexes/ordered?hitsPerPage=10").await;
            assert_eq!(stored["nbHits"], 2);
        } else {
            assert_named_record(expected, multi, &search, status, &document, &response);
        }
        assert_eq!(
            (after.0 - before.0, after.1 - before.1),
            (2 - delete_count, delete_count),
            "usage counts input operations, not folded writes"
        );
        if multi {
            assert_eq!(ids[2], "B");
            assert!(response["taskID"].get("ordered").is_some());
            assert!(response["taskID"].get("other").is_some());
            let (status, other) = read(&app, "/1/indexes/other/B").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(other["sentinel"], true);
        }
    }

    macro_rules! case_tests {
        ($($single:ident, $multi:ident, $case:literal;)*) => {$ (
            #[tokio::test] async fn $single() { run($case, false).await; }
            #[tokio::test] async fn $multi() { run($case, true).await; }
        )*};
    }
    case_tests! {
        a_add_delete, a_add_delete_multi, "a";
        b_delete_add, b_delete_add_multi, "b";
        c_repeated_save, c_repeated_save_multi, "c";
        d_add_partial, d_add_partial_multi, "d";
        e_two_partials, e_two_partials_multi, "e";
        f_two_increments, f_two_increments_multi, "f";
        g_update_partial, g_update_partial_multi, "g";
        h_partial_update, h_partial_update_multi, "h";
        i_add_no_create, i_add_no_create_multi, "i";
        j_delete_partial, j_delete_partial_multi, "j";
        k_anonymous_records, k_anonymous_records_multi, "k";
    }

    #[tokio::test]
    async fn missing_no_create_still_counts_the_client_operation() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = app(state.clone());
        let response = post(&app, "/1/indexes/ordered/batch", json!({"requests":[{"action":"partialUpdateObjectNoCreate","body":{"objectID":"A","x":1}}]})).await;
        assert_eq!(response["objectIDs"], json!(["A"]));
        assert_eq!(usage(&state), (1, 0));
        assert_eq!(state.manager.tenant_doc_count("ordered"), Some(0));
    }
}

mod preflight_write_validation {
    use super::*;
    use serde_json::{json, Value};

    const SIZE_HELP: &str = "https://www.algolia.com/doc/guides/sending-and-managing-data/prepare-your-data/in-depth/index-and-records-size-and-usage-limitations/#record-size-limits";

    async fn request(
        app: Router,
        method: &str,
        path: &str,
        body: Value,
    ) -> axum::response::Response<Body> {
        app.layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn assert_size_error(
        response: axum::response::Response<Body>,
        prefix: &str,
        size: usize,
    ) {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            crate::test_helpers::body_json(response).await,
            json!({
                "message": format!("{prefix} is too big size={size}/100000 bytes. Please have a look at {SIZE_HELP}"),
                "status": 400,
            })
        );
    }

    #[tokio::test]
    async fn preflight_put_rejects_before_deleting_original() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("size").unwrap();
        let original =
            Document::from_json(&json!({"objectID":"oversized", "title":"keep me"})).unwrap();
        state
            .manager
            .add_documents_sync("size", vec![original.clone()])
            .await
            .unwrap();
        let original = state
            .manager
            .get_document("size", "oversized")
            .unwrap()
            .unwrap()
            .to_json();
        let before = state.manager.tenant_tasks_snapshot_for_test("size").len();
        let response = request(
            make_write_guard_app(state.clone()),
            "PUT",
            "/1/indexes/size/oversized",
            json!({"text":"x".repeat(120000)}),
        )
        .await;
        assert_size_error(response, "Record", 120011).await;
        assert_eq!(
            state
                .manager
                .get_document("size", "oversized")
                .unwrap()
                .unwrap()
                .to_json(),
            original
        );
        assert_eq!(
            state.manager.tenant_tasks_snapshot_for_test("size").len(),
            before
        );
    }

    #[tokio::test]
    async fn preflight_put_never_acknowledges_core_size_rejection() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(
            make_write_guard_app(state.clone()),
            "PUT",
            "/1/indexes/size/oversized",
            json!({"text":"x".repeat(4 * 1024 * 1024)}),
        )
        .await;
        assert_size_error(response, "Record", 4 * 1024 * 1024 + 11).await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("size")
            .is_empty());
    }

    // The write thread checks the merged record, so the refused patch has a
    // task; it applies nothing.
    #[tokio::test]
    async fn partial_create_over_the_limit_is_refused_and_creates_nothing() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(
            make_write_guard_app(state.clone()),
            "POST",
            "/1/indexes/size/missing/partial",
            json!({"text":"x".repeat(120000)}),
        )
        .await;
        assert_size_error(response, "Record", 120011).await;
        assert!(state
            .manager
            .get_document("size", "missing")
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn preflight_auto_id_uses_algolia_size_error() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(
            make_write_guard_app(state.clone()),
            "POST",
            "/1/indexes/size",
            json!({"objectID":"oversized", "text":"x".repeat(120000)}),
        )
        .await;
        assert_size_error(response, "Record", 120034).await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("size")
            .is_empty());
    }

    #[tokio::test]
    async fn preflight_algolia_record_limit_is_decimal_100kb() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(
            make_write_guard_app(state.clone()),
            "POST",
            "/1/indexes/size",
            json!({"text":"x".repeat(99990)}),
        )
        .await;
        assert_size_error(response, "Record", 100001).await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("size")
            .is_empty());
    }

    #[tokio::test]
    async fn preflight_batch_partial_rejects_core_limit_before_delete() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("size").unwrap();
        // A legacy/imported record can exceed the HTTP limit and remain valid
        // for the core. A small patch must not turn it into a silent rejection.
        let original = Document::from_json(
            &json!({"objectID":"seed", "title":"x".repeat(3 * 1024 * 1024 - 1000)}),
        )
        .unwrap();
        state
            .manager
            .add_documents_sync("size", vec![original])
            .await
            .unwrap();
        let original = state.manager.get_document("size", "seed").unwrap().unwrap();
        let patch = json!({"objectID":"seed", "extension":"y".repeat(2000)});
        let merged = merge_partial_update(
            Some(original.clone()),
            "seed",
            patch.as_object().unwrap(),
            true,
        )
        .unwrap()
        .unwrap();
        // The merged record's content is held to the record-size limit.
        let mut content = merged.to_json();
        content.as_object_mut().unwrap().remove("_id");
        content.as_object_mut().unwrap().remove("objectID");
        let size = serde_json::to_vec(&content).unwrap().len();
        for (path, body, position) in [
            (
                "/1/indexes/size/batch",
                json!({"requests":[{"action":"partialUpdateObject","body":patch.clone()}]}),
                0,
            ),
            (
                "/1/indexes/*/batch",
                json!({"requests":[
                    {"indexName":"other","action":"addObject","body":{"objectID":"valid","title":"valid"}},
                    {"indexName":"size","action":"partialUpdateObject","body":patch}
                ]}),
                1,
            ),
        ] {
            let response = request(make_write_guard_app(state.clone()), "POST", path, body).await;
            if position == 0 {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    crate::test_helpers::body_json(response).await,
                    json!({
                        "message":format!("Record at the position {position} objectID=seed is too big size={size}/100000 bytes. Please have a look at {SIZE_HELP}"),
                        "status":400
                    })
                );
            } else {
                // The other index already committed. The oversized patch is
                // refused, but the whole request must not invite a resend.
                assert!(state
                    .manager
                    .get_document("other", "valid")
                    .unwrap()
                    .is_some());
                let tasks = state.manager.tenant_tasks_snapshot_for_test("other");
                assert_eq!(tasks.len(), 1);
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
                assert_eq!(body["taskID"], tasks[0].numeric_id);
                assert_eq!(body["status"], 503);
                assert!(body["message"].as_str().unwrap().contains("unknown"));
                assert!(body["message"].as_str().unwrap().contains(&format!(
                    "Record at the position {position} objectID=seed is too big size={size}/100000 bytes"
                )), "{body}");
            }
        }
        assert_eq!(
            state
                .manager
                .get_document("size", "seed")
                .unwrap()
                .unwrap()
                .to_json(),
            original.to_json()
        );
    }

    #[tokio::test]
    async fn preflight_batch_add_uses_algolia_size_error() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(make_write_guard_app(state.clone()), "POST", "/1/indexes/size/batch", json!({"requests":[{"action":"addObject","body":{"objectID":"oversized","text":"x".repeat(120000)}}]})).await;
        assert_size_error(
            response,
            "Record at the position 0 objectID=oversized",
            120034,
        )
        .await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("size")
            .is_empty());
    }

    #[tokio::test]
    async fn preflight_batch_add_without_id_uses_algolia_size_error() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(
            make_write_guard_app(state.clone()),
            "POST",
            "/1/indexes/size/batch",
            json!({"requests":[{"action":"addObject","body":{"text":"x".repeat(120000)}}]}),
        )
        .await;
        assert_size_error(response, "Record at the position 0", 120011).await;
    }

    #[tokio::test]
    async fn preflight_partial_checks_merged_record_before_delete() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("size").unwrap();
        let original =
            Document::from_json(&json!({"objectID":"seed", "title":"x".repeat(90000)})).unwrap();
        state
            .manager
            .add_documents_sync("size", vec![original])
            .await
            .unwrap();
        let original = state
            .manager
            .get_document("size", "seed")
            .unwrap()
            .unwrap()
            .to_json();
        let response = request(
            make_write_guard_app(state.clone()),
            "POST",
            "/1/indexes/size/seed/partial",
            json!({"extension":"y".repeat(20000)}),
        )
        .await;
        // Stuart's Nov27 decision: use actual minified JSON bytes, rather than
        // Algolia's opaque internal post-merge size estimate (110028).
        assert_size_error(response, "Record", 110027).await;
        assert_eq!(
            state
                .manager
                .get_document("size", "seed")
                .unwrap()
                .unwrap()
                .to_json(),
            original
        );
    }

    #[tokio::test]
    async fn preflight_multi_index_validates_before_first_group() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(make_write_guard_app(state.clone()), "POST", "/1/indexes/*/batch", json!({"requests":[
            {"indexName":"first", "action":"addObject", "body":{"objectID":"not-written","title":"valid"}},
            {"indexName":"second", "action":"addObject", "body":{"objectID":"oversized","text":"x".repeat(120000)}}
        ]})).await;
        assert_size_error(
            response,
            "Record at the position 1 objectID=oversized",
            120034,
        )
        .await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("first")
            .is_empty());
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("second")
            .is_empty());
    }

    #[tokio::test]
    async fn preflight_batch_partial_uses_algolia_size_error() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let response = request(make_write_guard_app(state.clone()), "POST", "/1/indexes/size/batch", json!({"requests":[{"action":"partialUpdateObject","body":{"objectID":"seed","text":"x".repeat(120000)}}]})).await;
        assert_size_error(response, "Record at the position 0 objectID=seed", 120029).await;
        assert!(state
            .manager
            .tenant_tasks_snapshot_for_test("size")
            .is_empty());
    }

    #[tokio::test]
    async fn preflight_batch_rejects_late_invalid_record_before_clear() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("size").unwrap();
        let original =
            Document::from_json(&json!({"objectID":"keep", "title":"baseline"})).unwrap();
        state
            .manager
            .add_documents_sync("size", vec![original])
            .await
            .unwrap();
        let before = state.manager.tenant_tasks_snapshot_for_test("size").len();
        let response = request(make_write_guard_app(state.clone()), "POST", "/1/indexes/size/batch", json!({"requests":[{"action":"clear"},{"action":"addObject","body":{"objectID":"oversized","text":"x".repeat(120000)}}]})).await;
        assert_size_error(
            response,
            "Record at the position 1 objectID=oversized",
            120034,
        )
        .await;
        assert!(state
            .manager
            .get_document("size", "keep")
            .unwrap()
            .is_some());
        assert_eq!(
            state.manager.tenant_tasks_snapshot_for_test("size").len(),
            before
        );
    }

    #[cfg(feature = "vector-search")]
    /// `refused_on_write_thread`: a partial update is checked once merged, on
    /// the write thread, so it has a task; other writes are refused before.
    async fn vector_rejection(
        method: &str,
        path: &str,
        body: Value,
        message: &str,
        refused_on_write_thread: bool,
    ) {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("size").unwrap();
        flapjack::index::settings::IndexSettings {
            embedders: Some(std::collections::HashMap::from([(
                "test".into(),
                json!({"source":"userProvided","dimensions":3}),
            )])),
            ..Default::default()
        }
        .save(tmp.path().join("size/settings.json"))
        .unwrap();
        state.manager.invalidate_settings_cache("size");
        state
            .manager
            .add_documents_sync(
                "size",
                vec![Document::from_json(&json!({"objectID":"seed", "title":"keep"})).unwrap()],
            )
            .await
            .unwrap();
        let original = state
            .manager
            .get_document("size", "seed")
            .unwrap()
            .unwrap()
            .to_json();
        let before = state.manager.tenant_tasks_snapshot_for_test("size").len();
        let response = request(make_write_guard_app(state.clone()), method, path, body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            crate::test_helpers::body_json(response).await,
            json!({"message":message,"status":400})
        );
        assert_eq!(
            state
                .manager
                .get_document("size", "seed")
                .unwrap()
                .unwrap()
                .to_json(),
            original
        );
        if !refused_on_write_thread {
            assert_eq!(
                state.manager.tenant_tasks_snapshot_for_test("size").len(),
                before
            );
        }
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test]
    async fn preflight_put_malformed_vectors_preserves_original() {
        vector_rejection("PUT", "/1/indexes/size/seed", json!({"_vectors":"invalid"}),
            "embedding error: _vectors must be a JSON object mapping embedder names to vectors, got string", false).await;
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test]
    async fn preflight_partial_vector_dimensions_preserves_original() {
        vector_rejection(
            "POST",
            "/1/indexes/size/seed/partial",
            json!({"_vectors":{"test":[0.1,0.2]}}),
            "embedder 'test': expected 3 dimensions, got 2",
            true,
        )
        .await;
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test]
    async fn preflight_batch_vector_elements_rejected_before_admission() {
        vector_rejection("POST", "/1/indexes/size/batch", json!({"requests":[{"action":"addObject","body":{"objectID":"seed","_vectors":{"test":[0.1,"bad",0.2]}}}]}),
            "embedder 'test': embedding error: _vectors array element [1] is not a number", false).await;
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test]
    async fn preflight_legacy_single_vector_dimensions_preserves_original() {
        vector_rejection(
            "POST",
            "/1/indexes/size/batch",
            json!({"objectID":"seed","_vectors":{"test":[0.1,0.2]}}),
            "embedder 'test': expected 3 dimensions, got 2",
            false,
        )
        .await;
    }
}

/// Build a minimal `AppState` backed by a temporary directory for use in pause-guard and size-limit tests.
fn make_write_guard_state(tmp: &TempDir) -> Arc<AppState> {
    let mut state = crate::test_helpers::TestStateBuilder::new(tmp).build();
    state.metrics_state = None;
    Arc::new(state)
}

/// Build an Axum `Router` wired to the document write handlers for use in pause-guard integration tests.
fn make_write_guard_app(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route("/1/indexes/:indexName/batch", post(super::add_documents))
            .route("/1/indexes/:indexName/:objectID", put(super::put_object))
            .route(
                "/1/indexes/:indexName/:objectID",
                delete(super::delete_object),
            )
            .route(
                "/1/indexes/:indexName/:objectID/partial",
                post(super::partial_update_object).put(super::partial_update_object),
            )
            .route(
                "/1/indexes/:indexName/deleteByQuery",
                post(super::delete_by_query),
            )
            .route("/1/indexes/:indexName", post(super::add_record_auto_id))
            .with_state(state),
    )
}

/// Verify that POST `/1/indexes/{indexName}/batch` returns 503 when the target index is paused.
#[tokio::test]
async fn test_add_documents_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/test_index/batch")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

/// Verify that PUT `/1/indexes/{indexName}/{objectID}` returns 503 when the target index is paused.
#[tokio::test]
async fn test_put_object_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/1/indexes/test_index/obj1")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

/// Verify that DELETE `/1/indexes/{indexName}/{objectID}` returns 503 when the target index is paused.
#[tokio::test]
async fn test_delete_object_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/1/indexes/test_index/obj1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

/// Verify that POST `/1/indexes/{indexName}/{objectID}/partial` returns 503 when the target index is paused.
#[tokio::test]
async fn test_partial_update_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/test_index/obj1/partial")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

/// Verify that POST `/1/indexes/{indexName}/deleteByQuery` returns 503 when the target index is paused.
#[tokio::test]
async fn test_delete_by_query_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/test_index/deleteByQuery")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

/// Verify that POST `/1/indexes/{indexName}` (auto-ID creation) returns 503 when the target index is paused.
#[tokio::test]
async fn test_add_record_auto_id_blocked_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/test_index")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("temporarily unavailable"));
}

// ── Reads-unaffected tests (2G) ─────────────────────────────────────

fn make_read_write_app(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route(
                "/1/indexes/:indexName/query",
                post(crate::handlers::search::search),
            )
            .route(
                "/1/indexes/:indexName/:objectID",
                axum::routing::get(super::get_object),
            )
            .route("/1/indexes/:indexName/batch", post(super::add_documents))
            .with_state(state),
    )
}

/// Verify that search requests are not blocked (no 503) when the target index is paused.
#[tokio::test]
async fn test_search_allowed_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_read_write_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/test_index/query")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"query":""}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should be anything but 503 — likely 404 (TenantNotFound) since no index exists
    assert_ne!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "search should NOT be blocked when index is paused; got 503"
    );
}

/// Verify that GET `/1/indexes/{indexName}/{objectID}` is not blocked (no 503) when the target index is paused.
#[tokio::test]
async fn test_get_object_allowed_when_paused() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.paused_indexes.pause("test_index");
    let app = make_read_write_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/1/indexes/test_index/obj1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should be anything but 503 — likely 500 or 404
    assert_ne!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "get_object should NOT be blocked when index is paused; got 503"
    );
}

// ── Cross-index isolation test (2H) ─────────────────────────────────

/// Verify that pausing index "foo" does not block writes to a different index "bar".
#[tokio::test]
async fn test_pause_does_not_affect_other_indexes() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    // Pause "foo" but write to "bar"
    state.paused_indexes.pause("foo");
    let app = make_write_guard_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/bar/batch")
                .header("Content-Type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    // "bar" is not paused — should NOT be 503
    assert_ne!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "writes to 'bar' should NOT be blocked when only 'foo' is paused; got 503"
    );
}

// ── check_record_size unit tests ───────────────────────────────────

#[test]
fn record_size_empty_doc_ok() {
    let doc: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    assert!(check_record_size(&doc).is_ok());
}

#[test]
fn record_size_small_doc_ok() {
    let doc = serde_json::json!({"name": "Alice", "age": 30});
    assert!(check_record_size(&doc).is_ok());
}

/// Verify that a record whose serialized size equals exactly `max_record_bytes()` passes the size check.
#[test]
fn record_size_at_limit_ok() {
    // Determine overhead empirically: serialize {"k":""} and measure
    let mut empty_map = serde_json::Map::new();
    empty_map.insert("k".to_string(), serde_json::Value::String(String::new()));
    let overhead = serde_json::to_vec(&empty_map).unwrap().len(); // e.g. {"k":""}

    let limit = max_record_bytes();
    let value_len = limit - overhead;
    let value: String = "x".repeat(value_len);
    let mut map = serde_json::Map::new();
    map.insert("k".to_string(), serde_json::Value::String(value));
    let serialized_len = serde_json::to_vec(&map).unwrap().len();
    assert_eq!(
        serialized_len, limit,
        "test setup: doc must be exactly at limit"
    );
    assert!(check_record_size(&map).is_ok());
}

/// Verify the HTTP size check emits an Algolia-compatible request error.
#[test]
fn record_size_one_byte_over_limit_rejected() {
    let mut empty_map = serde_json::Map::new();
    empty_map.insert("k".to_string(), serde_json::Value::String(String::new()));
    let overhead = serde_json::to_vec(&empty_map).unwrap().len();

    let limit = max_record_bytes();
    let value_len = limit - overhead + 1; // one byte over
    let value: String = "x".repeat(value_len);
    let mut map = serde_json::Map::new();
    map.insert("k".to_string(), serde_json::Value::String(value));
    let err = check_record_size(&map).unwrap_err();
    assert!(matches!(err, FlapjackError::InvalidQuery(_)));
    assert!(err.api_message().starts_with(&format!(
        "Record is too big size={}/{limit} bytes.",
        limit + 1
    )));
}

// ── Per-record size limit: HTTP integration tests ──────────────────

fn make_ingest_app(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route("/1/indexes/:indexName/batch", post(super::add_documents))
            .route("/1/indexes/:indexName", post(super::add_record_auto_id))
            .with_state(state),
    )
}

async fn post_ingest_json(
    app: Router,
    uri: &str,
    body: serde_json::Value,
) -> axum::http::Response<Body> {
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
}

fn delete_object_requests(count: usize) -> Vec<serde_json::Value> {
    (0..count)
        .map(|i| {
            serde_json::json!({
                "action": "deleteObject",
                "body": { "objectID": format!("missing-{i}") }
            })
        })
        .collect()
}

#[tokio::test]
async fn request_size_batch_count_over_default_returns_413() {
    assert!(
        std::env::var_os("FLAPJACK_MAX_BATCH_SIZE").is_none(),
        "default boundary test requires FLAPJACK_MAX_BATCH_SIZE to be unset"
    );

    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = make_ingest_app(state);
    let body = serde_json::json!({ "requests": delete_object_requests(10_001) });

    let resp = post_ingest_json(app, "/1/indexes/count/batch", body).await;

    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let json = crate::test_helpers::body_json(resp).await;
    assert_eq!(
        json,
        serde_json::json!({
            "message": "Batch size 10001 exceeds max 10000 documents",
            "status": 413
        })
    );
}

#[tokio::test]
async fn request_size_batch_count_at_default_is_accepted() {
    assert!(
        std::env::var_os("FLAPJACK_MAX_BATCH_SIZE").is_none(),
        "default boundary test requires FLAPJACK_MAX_BATCH_SIZE to be unset"
    );

    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = make_ingest_app(state);
    let body = serde_json::json!({ "requests": delete_object_requests(10_000) });

    let resp = post_ingest_json(app, "/1/indexes/count/batch", body).await;

    assert_eq!(resp.status(), StatusCode::OK);
}

/// Oversized batch records use Algolia's HTTP400 and positional error body.
#[tokio::test]
async fn request_size_batch_rejects_oversized_record() {
    assert!(
        std::env::var_os("FLAPJACK_MAX_RECORD_BYTES").is_none(),
        "default boundary test requires FLAPJACK_MAX_RECORD_BYTES to be unset"
    );

    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = make_ingest_app(state);

    let limit = max_record_bytes();
    let big_value: String = "x".repeat(limit + 1000);
    let record = serde_json::json!({ "objectID": "big1", "data": big_value });
    let record_size = serde_json::to_vec(&record).unwrap().len();
    let body = serde_json::json!({
        "requests": [{
            "action": "addObject",
            "body": record
        }]
    });

    let resp = post_ingest_json(app, "/1/indexes/test/batch", body).await;

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let json = crate::test_helpers::body_json(resp).await;
    assert_eq!(
        json,
        serde_json::json!({
            "message": format!("Record at the position 0 objectID=big1 is too big size={record_size}/100000 bytes. Please have a look at https://www.algolia.com/doc/guides/sending-and-managing-data/prepare-your-data/in-depth/index-and-records-size-and-usage-limitations/#record-size-limits"),
            "status": 400
        })
    );
}

/// Verify that `deleteObject` batch operations skip the record size check and succeed even though delete bodies are trivially small.
#[tokio::test]
async fn request_size_batch_delete_bypasses_size_check() {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = make_ingest_app(state);

    let body = serde_json::json!({
        "requests": [{
            "action": "deleteObject",
            "body": { "objectID": "nonexistent" }
        }]
    });

    let resp = post_ingest_json(app, "/1/indexes/test/batch", body).await;

    assert_eq!(resp.status(), StatusCode::OK);
}

/// The auto-ID endpoint returns Algolia's HTTP400 for an oversized record.
#[tokio::test]
async fn request_size_auto_id_rejects_oversized_record() {
    assert!(
        std::env::var_os("FLAPJACK_MAX_RECORD_BYTES").is_none(),
        "default boundary test requires FLAPJACK_MAX_RECORD_BYTES to be unset"
    );

    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = make_ingest_app(state);

    let limit = max_record_bytes();
    let big_value: String = "x".repeat(limit + 1000);
    let body = serde_json::json!({ "data": big_value });
    let record_size = serde_json::to_vec(&body).unwrap().len();

    let resp = post_ingest_json(app, "/1/indexes/test", body).await;

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let json = crate::test_helpers::body_json(resp).await;
    assert_eq!(
        json,
        serde_json::json!({
            "message": format!("Record is too big size={record_size}/100000 bytes. Please have a look at https://www.algolia.com/doc/guides/sending-and-managing-data/prepare-your-data/in-depth/index-and-records-size-and-usage-limitations/#record-size-limits"),
            "status": 400
        })
    );
}

mod stage4_multi_index {
    use super::*;
    use crate::test_helpers::body_json;
    use flapjack::types::{Document, TaskStatus};
    use serde_json::{json, Value};

    fn make_stage4_app(state: Arc<AppState>) -> Router {
        crate::router::app_id_layer(
            Router::new()
                .route("/1/indexes/:indexName/batch", post(super::add_documents))
                .route("/1/indexes/:indexName/objects", post(super::get_objects))
                .route(
                    "/1/indexes/:indexName",
                    get(crate::handlers::search::search_get),
                )
                .with_state(state),
        )
    }

    async fn post_json(app: &Router, uri: &str, body: Value) -> axum::http::Response<Body> {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn get_request(app: &Router, uri: &str) -> axum::http::Response<Body> {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn wait_for_task_succeeded(state: &Arc<AppState>, task_id: i64) {
        for _ in 0..200 {
            if let Ok(task) = state.manager.get_task(&task_id.to_string()) {
                if task.status == TaskStatus::Succeeded {
                    return;
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
        panic!("task {task_id} did not reach succeeded status");
    }

    fn save_index_settings(
        state: &Arc<AppState>,
        index_name: &str,
        settings: &flapjack::index::settings::IndexSettings,
    ) {
        let dir = state.manager.base_path.join(index_name);
        std::fs::create_dir_all(&dir).unwrap();
        settings.save(dir.join("settings.json")).unwrap();
        state.manager.invalidate_settings_cache(index_name);
    }

    async fn seed_docs(state: &Arc<AppState>, index_name: &str, docs: Vec<Value>) {
        state.manager.create_tenant(index_name).unwrap();
        let mut documents: Vec<Document> = Vec::new();
        for doc in docs {
            documents.push(Document::from_json(&doc).unwrap());
        }
        state
            .manager
            .add_documents_sync(index_name, documents)
            .await
            .unwrap();
    }

    /// Write documents to two different indexes via `*/batch` and verify each document lands in the correct index.
    #[tokio::test]
    async fn multi_index_batch_write_different_indexes() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_stage4_app(state.clone());

        let resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "idx_a", "body": { "objectID": "a1", "title": "alpha one" } },
                    { "action": "addObject", "indexName": "idx_b", "body": { "objectID": "b1", "title": "beta one" } },
                    { "action": "addObject", "indexName": "idx_a", "body": { "objectID": "a2", "title": "alpha two" } }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;

        assert_eq!(body["objectIDs"], json!(["a1", "a2", "b1"]));
        let task_a = body["taskID"]["idx_a"].as_i64().unwrap();
        let task_b = body["taskID"]["idx_b"].as_i64().unwrap();
        wait_for_task_succeeded(&state, task_a).await;
        wait_for_task_succeeded(&state, task_b).await;

        assert!(state.manager.get_document("idx_a", "a1").unwrap().is_some());
        assert!(state.manager.get_document("idx_a", "a2").unwrap().is_some());
        assert!(state.manager.get_document("idx_b", "b1").unwrap().is_some());
    }

    /// Verify the multi-index batch response contains `objectIDs` as an array and `taskID` as a per-index map.
    #[tokio::test]
    async fn multi_index_batch_response_format() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_stage4_app(state.clone());

        let resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "fmt_idx", "body": { "objectID": "fmt1", "title": "format" } }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;

        assert_eq!(body["objectIDs"], json!(["fmt1"]));
        assert!(
            body["taskID"].is_object(),
            "taskID must be a map for * path"
        );
        let task_id = body["taskID"]["fmt_idx"].as_i64().unwrap();
        wait_for_task_succeeded(&state, task_id).await;
    }

    /// Exercise addObject, updateObject, partialUpdateObject, and deleteObject in a single multi-index batch and verify each action's effect on stored documents.
    #[tokio::test]
    async fn multi_index_batch_all_actions() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        seed_docs(
            &state,
            "all_actions_idx",
            vec![
                json!({"objectID": "upd1", "title": "before", "category": "old"}),
                json!({"objectID": "part1", "title": "partial", "count": 1}),
                json!({"objectID": "del1", "title": "delete me"}),
            ],
        )
        .await;
        let app = make_stage4_app(state.clone());

        let resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "all_actions_idx", "body": { "objectID": "add1", "title": "added" } },
                    { "action": "updateObject", "indexName": "all_actions_idx", "body": { "objectID": "upd1", "title": "after" } },
                    { "action": "partialUpdateObject", "indexName": "all_actions_idx", "body": { "objectID": "part1", "count": { "_operation": "Increment", "value": 2 } } },
                    { "action": "deleteObject", "indexName": "all_actions_idx", "body": { "objectID": "del1" } }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let task_id = body["taskID"]["all_actions_idx"].as_i64().unwrap();
        wait_for_task_succeeded(&state, task_id).await;

        assert!(state
            .manager
            .get_document("all_actions_idx", "add1")
            .unwrap()
            .is_some());
        let updated = state
            .manager
            .get_document("all_actions_idx", "upd1")
            .unwrap()
            .unwrap();
        assert_eq!(
            updated.fields.get("title"),
            Some(&FieldValue::Text("after".to_string()))
        );
        assert!(
            !updated.fields.contains_key("category"),
            "updateObject must replace the object"
        );

        let partial = state
            .manager
            .get_document("all_actions_idx", "part1")
            .unwrap()
            .unwrap();
        assert_eq!(partial.fields.get("count"), Some(&FieldValue::Integer(3)));
        assert!(state
            .manager
            .get_document("all_actions_idx", "del1")
            .unwrap()
            .is_none());
    }

    /// Verify that a multi-index batch returns 400 with a descriptive message when an operation omits `indexName`.
    #[tokio::test]
    async fn multi_index_batch_missing_index_name_error() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_stage4_app(state);

        let resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "body": { "objectID": "x1", "title": "missing index name" } }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        let message = body["message"].as_str().unwrap_or_default();
        assert!(message.contains("Missing indexName"));
    }

    /// Verify that a single-index batch endpoint returns 400 when any operation includes an `indexName` field.
    #[tokio::test]
    async fn single_index_batch_rejects_index_name_in_body() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_stage4_app(state);

        let resp = post_json(
            &app,
            "/1/indexes/single_idx/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "other_idx", "body": { "objectID": "x1", "title": "must fail" } }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        let message = body["message"].as_str().unwrap_or_default();
        assert!(message.contains("The indexName attribute is only allowed on multiple indexes"));
    }

    /// Verify that `getObjects` retrieves documents from multiple indexes in a single request.
    #[tokio::test]
    async fn multi_index_get_objects_different_indexes() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        seed_docs(
            &state,
            "obj_idx_a",
            vec![json!({"objectID": "a1", "title": "alpha"})],
        )
        .await;
        seed_docs(
            &state,
            "obj_idx_b",
            vec![json!({"objectID": "b1", "title": "beta"})],
        )
        .await;
        let app = make_stage4_app(state);

        let resp = post_json(
            &app,
            "/1/indexes/*/objects",
            json!({
                "requests": [
                    { "indexName": "obj_idx_a", "objectID": "a1" },
                    { "indexName": "obj_idx_b", "objectID": "b1" }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["results"][0]["objectID"], "a1");
        assert_eq!(body["results"][1]["objectID"], "b1");
    }

    /// Verify that `getObjects` returns `null` entries for object IDs that do not exist in the index.
    #[tokio::test]
    async fn multi_index_get_objects_null_for_missing() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        seed_docs(
            &state,
            "obj_missing_idx",
            vec![json!({"objectID": "exists", "title": "present"})],
        )
        .await;
        let app = make_stage4_app(state);

        let resp = post_json(
            &app,
            "/1/indexes/*/objects",
            json!({
                "requests": [
                    { "indexName": "obj_missing_idx", "objectID": "exists" },
                    { "indexName": "obj_missing_idx", "objectID": "does_not_exist" }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert!(body["results"][0].is_object());
        assert!(body["results"][1].is_null());
    }

    /// Verify that `attributesToRetrieve` filters the returned fields, keeping only the requested attributes plus `objectID`.
    #[tokio::test]
    async fn multi_index_get_objects_attributes_to_retrieve() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        seed_docs(
            &state,
            "obj_attrs_idx",
            vec![json!({"objectID": "a1", "title": "alpha", "category": "electronics", "brand": "acme"})],
        )
        .await;
        let app = make_stage4_app(state);

        let resp = post_json(
            &app,
            "/1/indexes/*/objects",
            json!({
                "requests": [
                    { "indexName": "obj_attrs_idx", "objectID": "a1", "attributesToRetrieve": ["title"] }
                ]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let obj = &body["results"][0];
        assert_eq!(obj["objectID"], "a1");
        assert_eq!(obj["title"], "alpha");
        assert!(obj.get("category").is_none());
        assert!(obj.get("brand").is_none());
    }

    /// End-to-end test: write documents to multiple indexes via batch, then retrieve them with `getObjects` and verify contents.
    #[tokio::test]
    async fn multi_index_batch_write_then_get_objects_e2e() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_stage4_app(state.clone());

        let write_resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "e2e_get_a", "body": { "objectID": "a1", "title": "alpha doc" } },
                    { "action": "addObject", "indexName": "e2e_get_b", "body": { "objectID": "b1", "title": "beta doc" } }
                ]
            }),
        )
        .await;
        assert_eq!(write_resp.status(), StatusCode::OK);
        let write_body = body_json(write_resp).await;
        wait_for_task_succeeded(&state, write_body["taskID"]["e2e_get_a"].as_i64().unwrap()).await;
        wait_for_task_succeeded(&state, write_body["taskID"]["e2e_get_b"].as_i64().unwrap()).await;

        let read_resp = post_json(
            &app,
            "/1/indexes/*/objects",
            json!({
                "requests": [
                    { "indexName": "e2e_get_a", "objectID": "a1" },
                    { "indexName": "e2e_get_b", "objectID": "b1" }
                ]
            }),
        )
        .await;
        assert_eq!(read_resp.status(), StatusCode::OK);
        let read_body = body_json(read_resp).await;
        assert_eq!(read_body["results"][0]["title"], "alpha doc");
        assert_eq!(read_body["results"][1]["title"], "beta doc");
    }

    /// End-to-end test: write documents via multi-index batch, wait for indexing, then search by query and verify hits.
    #[tokio::test]
    async fn get_search_after_batch_write_e2e() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        state.manager.create_tenant("e2e_search_idx").unwrap();
        save_index_settings(
            &state,
            "e2e_search_idx",
            &flapjack::index::settings::IndexSettings {
                searchable_attributes: Some(vec!["title".to_string()]),
                ..Default::default()
            },
        );
        let app = make_stage4_app(state.clone());

        let write_resp = post_json(
            &app,
            "/1/indexes/*/batch",
            json!({
                "requests": [
                    { "action": "addObject", "indexName": "e2e_search_idx", "body": { "objectID": "l1", "title": "laptop pro" } },
                    { "action": "addObject", "indexName": "e2e_search_idx", "body": { "objectID": "p1", "title": "phone max" } }
                ]
            }),
        )
        .await;
        assert_eq!(write_resp.status(), StatusCode::OK);
        let write_body = body_json(write_resp).await;
        wait_for_task_succeeded(
            &state,
            write_body["taskID"]["e2e_search_idx"].as_i64().unwrap(),
        )
        .await;

        let search_resp = get_request(
            &app,
            "/1/indexes/e2e_search_idx?query=laptop&hitsPerPage=10",
        )
        .await;
        assert_eq!(search_resp.status(), StatusCode::OK);
        let search_body = body_json(search_resp).await;
        assert!(search_body["nbHits"].as_u64().unwrap() >= 1);
        let hits = search_body["hits"].as_array().unwrap();
        assert!(hits.iter().any(|h| h["title"]
            .as_str()
            .map(|t| t.contains("laptop"))
            .unwrap_or(false)));
    }
}

// ── Content-hash auto-IDs and idempotency-key dedup (PL-8 Stage 2) ──
//
// These tests pin the write-loss-recovery contract: identical request bodies
// must produce identical auto-IDs (so client retries upsert instead of
// duplicating) and an explicit `X-Flapjack-Idempotency-Key` header must dedup
// the entire response on retry.
mod content_hash_and_idempotency {
    use super::*;
    use crate::auth::AuthenticatedAppId;
    use crate::router::app_id_layer;
    use crate::test_helpers::body_json;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use tempfile::tempdir;

    fn make_app(state: Arc<AppState>) -> Router {
        app_id_layer(
            Router::new()
                .route("/1/indexes/:indexName", post(super::add_record_auto_id))
                .route("/1/indexes/:indexName/batch", post(super::add_documents))
                .with_state(state),
        )
    }

    /// TODO: Document post_auto_id.
    async fn post_auto_id(
        app: &Router,
        index: &str,
        body: Value,
        idem_key: Option<&str>,
        app_id_override: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("/1/indexes/{}", index))
            .header("content-type", "application/json");
        if let Some(k) = idem_key {
            builder = builder.header("x-flapjack-idempotency-key", k);
        }
        let mut request = builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        if let Some(app_id) = app_id_override {
            request
                .extensions_mut()
                .insert(AuthenticatedAppId(app_id.to_string()));
        }
        let resp = app.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let json = body_json(resp).await;
        (status, json)
    }

    /// TODO: Document post_batch.
    async fn post_batch(
        app: &Router,
        index: &str,
        body: Value,
        idem_key: Option<&str>,
        app_id_override: Option<&str>,
    ) -> (StatusCode, Value) {
        let (status, _headers, raw_bytes) =
            post_batch_raw(app, index, body, idem_key, app_id_override).await;
        let json: Value =
            serde_json::from_slice(&raw_bytes).expect("batch response should be json");
        (status, json)
    }

    /// Drive the batch endpoint and return the raw status, response headers, and
    /// body bytes. Headers are captured before the body is consumed so callers can
    /// assert on the `x-flapjack-idempotency-replayed` marker alongside the exact
    /// replayed bytes. This is the single owner of batch request construction and
    /// idempotency/app-id header setup; `post_batch` delegates here.
    async fn post_batch_raw(
        app: &Router,
        index: &str,
        body: Value,
        idem_key: Option<&str>,
        app_id_override: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("/1/indexes/{}/batch", index))
            .header("content-type", "application/json");
        if let Some(key) = idem_key {
            builder = builder.header("x-flapjack-idempotency-key", key);
        }
        let mut request = builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        if let Some(app_id) = app_id_override {
            request
                .extensions_mut()
                .insert(AuthenticatedAppId(app_id.to_string()));
        }
        let resp = app.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("batch response body should be readable")
            .to_vec();
        (status, headers, raw)
    }

    /// TODO: Document install_idempotency_store_failure_trigger.
    fn install_idempotency_store_failure_trigger(state: &Arc<AppState>) {
        let cache_path = state
            .idempotency_cache
            .persistence_path()
            .expect("test requires persistent idempotency cache")
            .to_path_buf();
        let conn = Connection::open(cache_path).expect("open idempotency sqlite db");
        conn.execute(
            "CREATE TRIGGER idempotency_store_fail_before_insert
             BEFORE INSERT ON idempotency_cache
             BEGIN
                 SELECT RAISE(FAIL, 'forced idempotency store failure');
             END;",
            [],
        )
        .expect("install sqlite trigger to force post-commit idempotency store failure");
    }

    /// TODO: Document index_document_count.
    fn index_document_count(state: &Arc<AppState>, index_name: &str) -> usize {
        let index = state
            .manager
            .get_or_load(index_name)
            .expect("index should load for document-count assertion");
        index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .map(|segment| segment.num_docs() as usize)
            .sum()
    }

    /// Same body in two separate auto-ID calls must produce the same objectID
    /// so a retried POST upserts rather than creates a duplicate document.
    #[tokio::test]
    async fn test_auto_id_same_body_same_objectid() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());

        let body = json!({"title": "hello", "count": 1, "tags": ["x", "y"]});
        let (s1, r1) = post_auto_id(&app, "idem_idx", body.clone(), None, None).await;
        let (s2, r2) = post_auto_id(&app, "idem_idx", body, None, None).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::CREATED);
        let id1 = r1["objectID"].as_str().expect("objectID present");
        let id2 = r2["objectID"].as_str().expect("objectID present");
        assert_eq!(
            id1, id2,
            "identical bodies must yield identical content-hash objectIDs",
        );
        // The two taskIDs may differ (each request enqueues a write), but the
        // shared object ID is what makes the retry safe — same key into the
        // index ⇒ upsert at storage layer, not a duplicate row.
    }

    // Algolia saveObject examples supply objectID in the POST body:
    // https://www.algolia.com/doc/rest-api/search/save-object
    #[tokio::test]
    async fn test_auto_id_post_preserves_supplied_objectid_and_upserts() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());
        for title in ["first", "updated"] {
            let (status, response) = post_auto_id(
                &app,
                "supplied_idx",
                json!({"objectID":"supplied-id", "id":"other-id", "title":title}),
                None,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(response["objectID"], "supplied-id");
        }
        assert!(
            state
                .manager
                .wait_for_pending_tasks(std::time::Duration::from_secs(5))
                .await
        );
        let doc = state
            .manager
            .get_document("supplied_idx", "supplied-id")
            .unwrap()
            .expect("record stored under supplied ID");
        assert_eq!(
            doc.fields.get("title"),
            Some(&FieldValue::Text("updated".into()))
        );
        assert_eq!(index_document_count(&state, "supplied_idx"), 1);
        assert!(state
            .manager
            .get_document("supplied_idx", "other-id")
            .unwrap()
            .is_none());
    }

    /// Distinct bodies must produce distinct objectIDs.
    #[tokio::test]
    async fn test_auto_id_different_body_different_objectid() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let (_, r1) = post_auto_id(&app, "diff_idx", json!({"x": 1}), None, None).await;
        let (_, r2) = post_auto_id(&app, "diff_idx", json!({"x": 2}), None, None).await;

        assert_ne!(r1["objectID"], r2["objectID"]);
    }

    /// Explicit objectID supplied via the batch addObject path must be preserved
    /// (no content-hash override). Auto-ID is only the fallback for missing IDs.
    #[tokio::test]
    async fn test_explicit_objectid_not_overridden() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let body = json!({
            "requests": [
                { "action": "addObject", "body": { "objectID": "explicit-keepme", "title": "kept" } }
            ]
        });
        let (status, response) = post_batch(&app, "explicit_idx", body, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["objectIDs"][0], "explicit-keepme");
    }

    /// Batch addObject without an explicit objectID must use the same content-hash
    /// helper as the single-record auto-ID path so the two paths converge.
    #[tokio::test]
    async fn test_batch_auto_id_same_body_same_objectid() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let doc = json!({"name": "alpha", "score": 7});
        let batch_body = json!({"requests": [{"action": "addObject", "body": doc.clone()}]});

        let (_, b1) = post_batch(&app, "batch_idx", batch_body.clone(), None, None).await;
        let (_, b2) = post_batch(&app, "batch_idx", batch_body, None, None).await;

        let id_b1 = b1["objectIDs"][0].as_str().unwrap();
        let id_b2 = b2["objectIDs"][0].as_str().unwrap();
        assert_eq!(id_b1, id_b2, "batch addObject must produce stable IDs");

        // Same body via the single-record auto-ID path must converge on the same ID.
        let (_, r_auto) = post_auto_id(&app, "batch_idx", doc, None, None).await;
        assert_eq!(
            id_b1,
            r_auto["objectID"].as_str().unwrap(),
            "batch and single-record auto-ID paths must share the same hash helper",
        );
    }

    /// Two requests with the same X-Flapjack-Idempotency-Key must return the
    /// cached response from the first call, even when the body differs.
    #[tokio::test]
    async fn test_idempotency_key_dedup() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let key = "client-retry-abc-123";
        let (s1, r1) = post_auto_id(&app, "key_idx", json!({"v": 1}), Some(key), None).await;
        let (s2, r2) = post_auto_id(&app, "key_idx", json!({"v": 2}), Some(key), None).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::CREATED);
        assert_eq!(r1["objectID"], r2["objectID"]);
        assert_eq!(r1["taskID"], r2["taskID"]);
        assert_eq!(r1["createdAt"], r2["createdAt"]);
    }

    /// Without an idempotency key, distinct bodies must remain independent —
    /// the dedup cache must not conflate unrelated requests.
    #[tokio::test]
    async fn test_no_idempotency_key_independent() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let (_, r1) = post_auto_id(&app, "noidem_idx", json!({"v": "a"}), None, None).await;
        let (_, r2) = post_auto_id(&app, "noidem_idx", json!({"v": "b"}), None, None).await;
        assert_ne!(r1["objectID"], r2["objectID"]);
    }

    /// Same idempotency key in the same index but different applications must not replay across apps.
    #[tokio::test]
    async fn test_idempotency_key_isolated_across_applications() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());

        let key = "same-key-different-apps";
        let (s1, r1) = post_auto_id(
            &app,
            "app_scope_idx",
            json!({"title": "doc from app a"}),
            Some(key),
            Some("app-a"),
        )
        .await;
        let (s2, r2) = post_auto_id(
            &app,
            "app_scope_idx",
            json!({"title": "doc from app b"}),
            Some(key),
            Some("app-b"),
        )
        .await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::CREATED);
        assert_ne!(r1["taskID"], r2["taskID"]);

        let id1 = r1["objectID"].as_str().expect("first object id");
        let id2 = r2["objectID"].as_str().expect("second object id");
        assert!(state
            .manager
            .get_document("app_scope_idx", id1)
            .unwrap()
            .is_some());
        assert!(state
            .manager
            .get_document("app_scope_idx", id2)
            .unwrap()
            .is_some());
        assert_ne!(id1, id2);
        assert_eq!(
            index_document_count(&state, "app_scope_idx"),
            2,
            "same idempotency key across different applications must produce exactly two persisted documents in the shared index"
        );
    }

    /// Same app and key but different indexes must not cross-replay.
    #[tokio::test]
    async fn test_idempotency_key_isolated_across_indexes() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());

        let key = "same-key-different-indexes";
        let (s1, r1) = post_auto_id(
            &app,
            "scope_idx_a",
            json!({"title": "doc for index a"}),
            Some(key),
            Some("shared-app"),
        )
        .await;
        let (s2, r2) = post_auto_id(
            &app,
            "scope_idx_b",
            json!({"title": "doc for index b"}),
            Some(key),
            Some("shared-app"),
        )
        .await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::CREATED);
        assert_ne!(r1["taskID"], r2["taskID"]);
        assert!(state
            .manager
            .get_document("scope_idx_a", r1["objectID"].as_str().unwrap())
            .unwrap()
            .is_some());
        assert!(state
            .manager
            .get_document("scope_idx_b", r2["objectID"].as_str().unwrap())
            .unwrap()
            .is_some());
    }

    /// Multi-index envelope dedup must replay the exact first envelope response.
    #[tokio::test]
    async fn test_multi_index_batch_replay_returns_first_envelope_response() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let request_body = json!({
            "requests": [
                { "action": "addObject", "indexName": "multi_a", "body": { "objectID": "a1", "title": "alpha" } },
                { "action": "addObject", "indexName": "multi_b", "body": { "objectID": "b1", "title": "beta" } }
            ]
        });
        let key = "multi-index-envelope-key";
        let (s1, _h1, raw1) =
            post_batch_raw(&app, "*", request_body.clone(), Some(key), Some("app-a")).await;
        let (s2, _h2, raw2) =
            post_batch_raw(&app, "*", request_body, Some(key), Some("app-a")).await;

        assert_eq!(s1, StatusCode::OK);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(
            raw1, raw2,
            "multi-index envelope replay must return byte-for-byte identical cached response body"
        );
    }

    /// A retried single-index batch with the same idempotency key must replay the
    /// first write's exact response, mark it with `x-flapjack-idempotency-replayed:
    /// true`, and never apply the second (different) body. This is the core connector
    /// retry contract: a repeat is a replay, not a second write.
    #[tokio::test]
    async fn test_batch_idempotency_replay_marks_and_replays_first_response() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());

        let key = "batch-retry-key";
        let first_object_id = "idem-first";
        let second_body_object_id = "idem-second";
        let first_body = json!({
            "requests": [
                { "action": "addObject", "body": { "objectID": first_object_id, "title": "first" } }
            ]
        });
        let second_body = json!({
            "requests": [
                { "action": "addObject", "body": { "objectID": second_body_object_id, "title": "second" } }
            ]
        });

        let (s1, h1, raw1) =
            post_batch_raw(&app, "idem", first_body, Some(key), Some("app-a")).await;
        assert_eq!(s1, StatusCode::OK);
        assert!(
            h1.get("x-flapjack-idempotency-replayed").is_none(),
            "the first write must not be marked as a replay"
        );
        let parsed1: Value = serde_json::from_slice(&raw1).expect("first batch response is json");
        let first_task_id = parsed1["taskID"].clone();
        let first_object_ids = parsed1["objectIDs"].clone();
        assert_eq!(first_object_ids[0], first_object_id);

        let (s2, h2, raw2) =
            post_batch_raw(&app, "idem", second_body, Some(key), Some("app-a")).await;
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(
            h2.get("x-flapjack-idempotency-replayed")
                .expect("replay must carry the replayed marker header"),
            "true",
            "the retried write must be marked as a replay"
        );
        assert_eq!(
            raw1, raw2,
            "replay must return the first response's bytes exactly, unchanged by the second body"
        );
        let parsed2: Value =
            serde_json::from_slice(&raw2).expect("replayed batch response is json");
        assert_eq!(
            parsed2["taskID"], first_task_id,
            "replay must reuse the first taskID, proving the second body was not enqueued"
        );
        assert_eq!(
            parsed2["objectIDs"], first_object_ids,
            "replay must report the first objectIDs, not the second body's"
        );

        // The second body must never have been applied — only the first document lands.
        assert!(
            state
                .manager
                .get_document("idem", first_object_id)
                .unwrap()
                .is_some(),
            "first write's document must be persisted"
        );
        assert!(
            state
                .manager
                .get_document("idem", second_body_object_id)
                .unwrap()
                .is_none(),
            "second body must not be applied on a replayed request"
        );
        assert_eq!(
            index_document_count(&state, "idem"),
            1,
            "an idempotent replay must leave exactly one document in the index"
        );
    }

    /// The batch replay scope is per application: the same idempotency key against
    /// the same index from a different app must be a fresh write, not a cross-app
    /// replay, so both explicit objectIDs land.
    #[tokio::test]
    async fn test_batch_idempotency_key_isolated_across_applications() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state.clone());

        let index = "batch_app_scope_idx";
        let key = "batch-shared-key-across-apps";
        let body_a = json!({
            "requests": [
                { "action": "addObject", "body": { "objectID": "app-a-doc", "title": "from app a" } }
            ]
        });
        let body_b = json!({
            "requests": [
                { "action": "addObject", "body": { "objectID": "app-b-doc", "title": "from app b" } }
            ]
        });

        let (s1, _h1, raw1) = post_batch_raw(&app, index, body_a, Some(key), Some("app-a")).await;
        let (s2, h2, raw2) = post_batch_raw(&app, index, body_b, Some(key), Some("app-b")).await;

        assert_eq!(s1, StatusCode::OK);
        assert_eq!(s2, StatusCode::OK);
        assert!(
            h2.get("x-flapjack-idempotency-replayed").is_none(),
            "the same key from a different app must not replay"
        );
        let parsed1: Value = serde_json::from_slice(&raw1).unwrap();
        let parsed2: Value = serde_json::from_slice(&raw2).unwrap();
        assert_ne!(
            parsed1["taskID"], parsed2["taskID"],
            "cross-app writes must enqueue distinct tasks"
        );

        assert!(state
            .manager
            .get_document(index, "app-a-doc")
            .unwrap()
            .is_some());
        assert!(state
            .manager
            .get_document(index, "app-b-doc")
            .unwrap()
            .is_some());
        assert_eq!(
            index_document_count(&state, index),
            2,
            "same idempotency key across different applications must persist both batch documents"
        );
    }

    /// Open-mode requests without auth headers still flow through the shared app_id_layer fallback.
    #[tokio::test]
    async fn test_open_mode_default_application_id_replays_consistently() {
        let tmp = TempDir::new().unwrap();
        let state = make_write_guard_state(&tmp);
        let app = make_app(state);

        let key = "open-mode-default-app";
        let (s1, r1) = post_auto_id(&app, "open_mode_idx", json!({"v": 1}), Some(key), None).await;
        let (s2, r2) = post_auto_id(&app, "open_mode_idx", json!({"v": 2}), Some(key), None).await;

        assert_eq!(s1, StatusCode::CREATED);
        assert_eq!(s2, StatusCode::CREATED);
        assert_eq!(r1, r2);
    }

    /// TODO: Document test_auto_id_post_commit_idempotency_store_failure_preserves_created_response.
    #[tokio::test]
    async fn test_auto_id_post_commit_idempotency_store_failure_preserves_created_response() {
        let env_guard = crate::test_helpers::with_env_var("FLAPJACK_IDEMPOTENCY_PERSISTENT", "1");
        let temp = tempdir().unwrap();
        let state = make_write_guard_state(&temp);
        install_idempotency_store_failure_trigger(&state);
        let app = make_app(state);

        let (status, body) = post_auto_id(
            &app,
            "fault_idx",
            json!({"title": "still committed"}),
            Some("store-fails-after-commit"),
            Some("app-fault"),
        )
        .await;

        drop(env_guard);
        assert_eq!(status, StatusCode::CREATED);
        assert!(body.get("taskID").and_then(|v| v.as_i64()).is_some());
        assert!(body.get("objectID").and_then(|v| v.as_str()).is_some());
    }

    /// TODO: Document test_batch_post_commit_idempotency_store_failure_preserves_success_response.
    #[tokio::test]
    async fn test_batch_post_commit_idempotency_store_failure_preserves_success_response() {
        let env_guard = crate::test_helpers::with_env_var("FLAPJACK_IDEMPOTENCY_PERSISTENT", "1");
        let temp = tempdir().unwrap();
        let state = make_write_guard_state(&temp);
        install_idempotency_store_failure_trigger(&state);
        let app = make_app(state);

        let (status, body) = post_batch(
            &app,
            "fault_batch_idx",
            json!({
                "requests": [
                    { "action": "addObject", "body": { "objectID": "k1", "title": "kept" } }
                ]
            }),
            Some("batch-store-fails-after-commit"),
            Some("app-fault"),
        )
        .await;

        drop(env_guard);
        assert_eq!(status, StatusCode::OK);
        assert!(body.get("taskID").and_then(|v| v.as_i64()).is_some());
        assert_eq!(body["objectIDs"], json!(["k1"]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_write_timeout_is_ambiguous_and_later_task_publishes() {
    use crate::handlers::replacement_overlay_facts_tests::call;
    use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
    use flapjack::{
        index::manager::replacement_overlay_test_support::before_http_commit, IndexManager,
    };
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let target = "ordinary-ambiguous-timeout";
    state.manager.create_tenant(target).unwrap();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    let (entered, observed) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = Mutex::new(released);
    let hook = before_http_commit(
        target,
        Arc::new(move |_| {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let request = app.clone();
    let writer = tokio::spawn(async move {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        IndexManager::with_durable_write_timeout_for_test(
            Duration::from_millis(25),
            request.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/ordinary-ambiguous-timeout/batch")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"requests":[{"action":"addObject","body":{"objectID":"same","marker":"eventually-committed"}}]}"#))
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
    });
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let retry = response.headers().get("retry-after").cloned();
    let ambiguity = response
        .headers()
        .get("x-flapjack-write-ambiguous")
        .cloned();
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    // Always release the owner before asserting the new response contract, so
    // the intentionally RED control cannot leave a worker held.
    release.send(()).unwrap();
    drop(hook);
    let task = body["taskID"]
        .as_i64()
        .expect("an admitted timeout retains its task");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, result) = call(
                &app,
                "GET",
                &format!("/1/task/{task}"),
                serde_json::Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            if result["status"] == "published" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let documents = state.manager.search(target, "", None, None, 10).unwrap();
    assert_eq!(documents.total, 1);
    assert_eq!(
        documents.documents[0].document.to_json()["marker"],
        "eventually-committed"
    );
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        retry.is_none(),
        "an unknown outcome must not invite a resend"
    );
    assert_eq!(ambiguity.unwrap(), "true");
    assert!(!body["message"].as_str().unwrap().contains("retry later"));
}

#[tokio::test]
#[serial_test::serial]
async fn preadmission_paused_write_keeps_retry_hint_without_a_task() {
    use crate::handlers::replacement_overlay_facts_tests::call;
    use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let target = "preadmission-pause";
    state.paused_indexes.pause(target);
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/preadmission-pause")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"marker":"not-admitted"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers().get("retry-after").unwrap(), "1");
    assert_ne!(
        response
            .headers()
            .get("x-flapjack-write-ambiguous")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(body.get("taskID").is_none());
    assert!(!root.path().join(target).exists());
    assert!(state
        .manager
        .tenant_tasks_snapshot_for_test(target)
        .is_empty());
    let (status, _) = call(&app, "GET", "/1/task/0", serde_json::Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    state.manager.graceful_shutdown().await;
    write_timeout_review_tests::assert_real_reservation_refusal().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_timeout_auto_id_retains_task_and_later_publishes() {
    use crate::handlers::replacement_overlay_facts_tests::call;
    use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
    use flapjack::{
        index::manager::replacement_overlay_test_support::before_http_commit, IndexManager,
    };
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let target = "auto-ambiguous-timeout";
    state.manager.create_tenant(target).unwrap();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    let (entered, observed) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = Mutex::new(released);
    let hook = before_http_commit(
        target,
        Arc::new(move |_| {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let request = app.clone();
    let writer = tokio::spawn(async move {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        IndexManager::with_durable_write_timeout_for_test(
            Duration::from_millis(25),
            request.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/auto-ambiguous-timeout")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"marker":"eventually-committed"}"#))
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
    });
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let retry = response.headers().get("retry-after").cloned();
    let ambiguity = response
        .headers()
        .get("x-flapjack-write-ambiguous")
        .cloned();
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    // Always release the owner before asserting the new response contract, so
    // the intentionally RED control cannot leave a worker held.
    release.send(()).unwrap();
    drop(hook);
    let task = body["taskID"]
        .as_i64()
        .expect("an admitted timeout retains its task");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, result) = call(
                &app,
                "GET",
                &format!("/1/task/{task}"),
                serde_json::Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            if result["status"] == "published" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let documents = state.manager.search(target, "", None, None, 10).unwrap();
    assert_eq!(documents.total, 1);
    assert_eq!(
        documents.documents[0].document.to_json()["marker"],
        "eventually-committed"
    );
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        retry.is_none(),
        "an unknown outcome must not invite a resend"
    );
    assert_eq!(ambiguity.unwrap(), "true");
    assert!(!body["message"].as_str().unwrap().contains("retry later"));
}

#[tokio::test]
#[serial_test::serial]
async fn review_timeout_preadmission_timeout_is_not_unknown() {
    use axum::response::IntoResponse;
    let response =
        FlapjackError::WriteNotAdmitted(Box::new(FlapjackError::WriteAckTimeout)).into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("x-flapjack-write-ambiguous")
            .unwrap(),
        "false"
    );
    assert_eq!(response.headers().get("retry-after").unwrap(), "1");
    let body = crate::test_helpers::body_json(response).await;
    assert!(
        !body["message"].as_str().unwrap().contains("unknown"),
        "{body}"
    );
    assert!(body.get("taskID").is_none());
    write_timeout_review_tests::assert_real_reservation_refusal().await;
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn review_timeout_rejected_add_keeps_main_400_body() {
    use crate::test_helpers::TestStateBuilder;
    use axum::response::IntoResponse;
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("rejected-add").unwrap();
    flapjack::index::settings::IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "test".into(),
            serde_json::json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    }
    .save(root.path().join("rejected-add/settings.json"))
    .unwrap();
    state.manager.invalidate_settings_cache("rejected-add");
    let document = Document::from_json(
        &serde_json::json!({"objectID":"rejected", "_vectors":{"test":[1.0,2.0]}}),
    )
    .unwrap();
    let error = match add_documents_tracked(&state, "rejected-add", vec![document]).await {
        Err(error) => error,
        Ok(_) => panic!("the commit must reject the invalid vector"),
    };
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = crate::test_helpers::body_json(response).await;
    state.manager.graceful_shutdown().await;
    assert!(body.get("taskID").is_none(), "{body}");
    assert_eq!(body["status"], 400);
    assert!(state
        .manager
        .get_document("rejected-add", "rejected")
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn review_timeout_non_timeout_add_errors_keep_original_responses() {
    use axum::response::IntoResponse;
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for source in [
        FlapjackError::InvalidDocument("commit rejected the record".into()),
        FlapjackError::Tantivy("commit failed".into()),
        FlapjackError::TooManyConcurrentWrites { current: 2, max: 1 },
    ] {
        let response = AddDocumentsError::durable_add_failed(73, source.clone()).into_response();
        let original = source.into_response();
        actual.push((
            response.status(),
            response.headers().clone(),
            crate::test_helpers::body_json(response).await,
        ));
        expected.push((
            original.status(),
            original.headers().clone(),
            crate::test_helpers::body_json(original).await,
        ));
    }
    assert_eq!(
        actual, expected,
        "400, 500 and contention 503 must keep their original bodies and hints"
    );
}

#[path = "geo_admission_tests.rs"]
mod geo_admission_tests;
