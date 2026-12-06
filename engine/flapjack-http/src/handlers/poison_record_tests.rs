//! A record whose conversion panics, through the public write routes.
//!
//! Such a record is rejected like any other record the write worker cannot
//! index: the request answers 400 with a message naming the record (and, like
//! every worker rejection today, no taskID), the record's earlier version
//! stays, the request's other records are stored, and the index keeps taking
//! writes. Before, the panic ended the
//! index's only write thread, so the request got no answer for 30 seconds and
//! every later write answered 429 until a restart. The restart case is
//! `index::manager::poison_record_replay_tests` in the core crate.
//!
//! The panic is injected (`panic_on_conversion_for_test`), so these tests do
//! not depend on any one conversion bug still existing.
use axum::http::{Method, StatusCode};
use axum::Router;
use flapjack::index::document::panic_on_conversion_for_test;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::time::{timeout, Duration};

use crate::test_helpers::{body_json, build_test_router, send_empty_request, send_json_request};

const INDEX: &str = "poison_records";
/// A rejected record answers in milliseconds; the bound is generous so a slow
/// runner never fails a correct answer. A dead write thread gives no answer
/// before its own 30 s acknowledgement timeout, so it still fails here (and an
/// answer it gave at that timeout would not be the 400 asserted).
const ANSWER_DEADLINE: Duration = Duration::from_secs(30);

async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let response = timeout(ANSWER_DEADLINE, async {
        match body {
            Some(body) => send_json_request(app, method, uri, body).await,
            None => send_empty_request(app, method, uri).await,
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{uri} gave no answer within {ANSWER_DEADLINE:?}"));
    let status = response.status();
    (status, body_json(response).await)
}

async fn task_status(app: &Router, task_id: &Value) -> Value {
    let (status, body) = call(
        app,
        Method::GET,
        &format!("/1/indexes/{INDEX}/task/{task_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "task {task_id}: {body}");
    body["status"].clone()
}

async fn save_and_publish(app: &Router, object_id: &str, title: &str) {
    let (status, body) = call(
        app,
        Method::PUT,
        &format!("/1/indexes/{INDEX}/{object_id}"),
        Some(json!({"objectID": object_id, "title": title})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "write of {object_id}: {body}");
    assert_eq!(task_status(app, &body["taskID"]).await, "published");
}

async fn get_title(app: &Router, object_id: &str) -> Value {
    let (status, body) = call(
        app,
        Method::GET,
        &format!("/1/indexes/{INDEX}/{object_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get {object_id}: {body}");
    body["title"].clone()
}

/// (objectID, title) of every hit for `query`, sorted.
async fn hits(app: &Router, query: &str) -> Vec<(String, String)> {
    let (status, body) = call(
        app,
        Method::POST,
        &format!("/1/indexes/{INDEX}/query"),
        Some(json!({"query": query})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut hits: Vec<_> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["objectID"].as_str().unwrap().to_string(),
                hit["title"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    hits.sort();
    hits
}

fn assert_rejection_names(body: &Value, object_id: &str) {
    assert_eq!(body["status"], 400, "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(object_id),
        "the message names the rejected record: {body}"
    );
}

/// saveObject of a record that cannot be converted answers 400 naming it,
/// get-object and search still return its earlier version, and the next
/// ordinary write to the index publishes.
#[tokio::test]
async fn poison_upsert_answers_400_keeps_the_old_version_and_the_index_writable() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    save_and_publish(&app, "poison-save", "oldversion").await;

    let _poison = panic_on_conversion_for_test("poison-save");
    // The stock client's saveObject: POST to the index with the objectID in
    // the body, replacing the record. (addOrUpdateObject's PUT route commits
    // an explicit delete before it admits the record, so it cannot keep the
    // earlier version of any record the write worker rejects.)
    let (status, body) = call(
        &app,
        Method::POST,
        &format!("/1/indexes/{INDEX}"),
        Some(json!({"objectID": "poison-save", "title": "newversion"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_rejection_names(&body, "poison-save");

    assert_eq!(get_title(&app, "poison-save").await, "oldversion");
    assert_eq!(
        hits(&app, "oldversion").await,
        [("poison-save".to_string(), "oldversion".to_string())]
    );
    assert!(hits(&app, "newversion").await.is_empty());

    save_and_publish(&app, "after-poison-save", "afterwards").await;
    assert_eq!(
        hits(&app, "afterwards").await,
        [("after-poison-save".to_string(), "afterwards".to_string())]
    );
}

/// A batch holding one such record among good ones: the good records are
/// stored and the request answers 400 naming the bad one, exactly as for any
/// record the write worker rejects, and the bad record keeps its earlier
/// version.
#[tokio::test]
async fn batch_with_one_poison_record_stores_the_others_and_answers_400() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    save_and_publish(&app, "poison-batch", "oldversion").await;

    let _poison = panic_on_conversion_for_test("poison-batch");
    let (status, body) = call(
        &app,
        Method::POST,
        &format!("/1/indexes/{INDEX}/batch"),
        Some(json!({"requests": [
            {"action": "addObject", "body": {"objectID": "good-1", "title": "batched"}},
            {"action": "updateObject", "body": {"objectID": "poison-batch", "title": "newversion"}},
            {"action": "addObject", "body": {"objectID": "good-2", "title": "batched"}},
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_rejection_names(&body, "poison-batch");

    assert_eq!(
        hits(&app, "batched").await,
        [
            ("good-1".to_string(), "batched".to_string()),
            ("good-2".to_string(), "batched".to_string()),
        ]
    );
    assert_eq!(get_title(&app, "poison-batch").await, "oldversion");
    assert!(hits(&app, "newversion").await.is_empty());

    save_and_publish(&app, "after-poison-batch", "afterwards").await;
}
