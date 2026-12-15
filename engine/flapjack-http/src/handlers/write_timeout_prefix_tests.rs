//! A later admitted task must remain observable after an earlier group commits.
use super::*;
use crate::handlers::replacement_overlay_facts_tests::call;
use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
use axum::http::HeaderMap;
use flapjack::index::manager::replacement_overlay_test_support::hold_http_queue;
use flapjack::{types::TaskStatus, IndexManager};
use serde_json::{json, Value};
use std::time::Duration;

async fn later_task_outcome(succeeds: bool) {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let later_index = if succeeds {
        "prefix-later-commit"
    } else {
        "prefix-later-fail"
    };
    for index in ["first", later_index] {
        state.manager.create_tenant(index).unwrap();
    }
    let mut hold = hold_http_queue(&state.manager, later_index, false);
    let router = build_test_router_for_state(state.clone(), &root, None, root.path());
    let payload = json!({"requests":[
        {"indexName":"first","action":"addObject","body":{"objectID":"a","value":1}},
        {"indexName":later_index,"action":"addObject","body":{"objectID":"b","value":2}}
    ]});
    let request = Request::builder()
        .method("POST")
        .uri("/1/indexes/*/batch")
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let response = IndexManager::with_durable_write_timeout_for_test(
        Duration::from_millis(500),
        router.clone().oneshot(request),
    )
    .await
    .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let first = state.manager.tenant_tasks_snapshot_for_test("first");
    let later = state.manager.tenant_tasks_snapshot_for_test(later_index);
    assert_eq!(first.len(), 1);
    assert_eq!(later.len(), 1, "B really entered admission");
    assert!(matches!(first[0].status, TaskStatus::Succeeded));
    assert!(matches!(
        later[0].status,
        TaskStatus::Enqueued | TaskStatus::Processing
    ));
    assert_ne!(first[0].numeric_id, later[0].numeric_id);
    // Finish the real held task even when testing the old, broken response.
    if succeeds {
        hold.resume_admitted().await;
        state
            .manager
            .wait_for_write_durable(&later[0].id)
            .await
            .unwrap();
    } else {
        let _failure = state.manager.fail_next_commit_for_test(later_index);
        hold.resume_admitted().await;
        assert!(state
            .manager
            .wait_for_write_durable(&later[0].id)
            .await
            .is_err());
        assert!(matches!(
            state.manager.get_task(&later[0].id).unwrap().status,
            TaskStatus::Failed(_)
        ));
    }
    drop(hold);
    let (task_status, task_body) = call(
        &router,
        "GET",
        &format!("/1/task/{}", body["taskID"]),
        Value::Null,
    )
    .await;
    let b = state.manager.get_document(later_index, "b").unwrap();
    state.manager.graceful_shutdown().await;
    assert_batch_reply(
        status,
        &headers,
        &body,
        first[0].numeric_id,
        later[0].numeric_id,
    );
    assert_later_task_result(succeeds, task_status, &task_body, b.is_some());
}

fn assert_batch_reply(
    status: StatusCode,
    headers: &HeaderMap,
    body: &Value,
    first_id: i64,
    later_id: i64,
) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers.get("x-flapjack-write-ambiguous").unwrap(), "true");
    assert!(headers.get("retry-after").is_none());
    assert_eq!(
        body["taskID"], later_id,
        "never substitute finished A for unknown B: {body}"
    );
    assert_eq!(body["committedTaskIDs"], json!({"first":first_id}));
}

fn assert_later_task_result(
    succeeds: bool,
    task_status: StatusCode,
    task_body: &Value,
    b_exists: bool,
) {
    if succeeds {
        assert_eq!(task_status, StatusCode::OK, "{task_body}");
        assert_eq!(task_body["status"], "published");
        assert!(b_exists);
    } else {
        assert_eq!(task_status, StatusCode::BAD_REQUEST, "{task_body}");
        assert_eq!(task_body["code"], "task_failed");
        assert!(!b_exists);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_prefix_keeps_later_task_that_eventually_fails() {
    later_task_outcome(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_prefix_keeps_later_task_that_eventually_commits() {
    later_task_outcome(true).await;
}
