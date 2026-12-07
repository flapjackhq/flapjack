//! Partial updates that overlap other writes to the same record.
//!
//! The index's write thread merges each patch onto the newest state of its
//! record: a record staged earlier in the same commit, else the published
//! one. So two overlapping patches keep both effects, two overlapping
//! increments add both, and a patch queued behind an unpublished save lands
//! on that save. Requests go through the full router. The overlap cases need
//! no fixture; the ordering cases hold one earlier commit so that the writes
//! under test land in one queue batch, each sent once the one before it has
//! its task.
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::handlers::AppState;
use crate::test_helpers::{
    body_json, build_test_router_for_state, send_empty_request, send_json_request, TestStateBuilder,
};

const ROUNDS: usize = 200;
const SIZE_HELP: &str = "https://www.algolia.com/doc/guides/sending-and-managing-data/prepare-your-data/in-depth/index-and-records-size-and-usage-limitations/#record-size-limits";

struct Fixture {
    _tmp: TempDir,
    state: Arc<AppState>,
    app: Router,
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    let app = build_test_router_for_state(Arc::clone(&state), &tmp, None, tmp.path());
    Fixture {
        _tmp: tmp,
        state,
        app,
    }
}

async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let response = match body {
        Some(body) => send_json_request(app, method, uri, body).await,
        None => send_empty_request(app, method, uri).await,
    };
    let status = response.status();
    (status, body_json(response).await)
}

fn spawn_call(
    app: &Router,
    method: Method,
    uri: String,
    body: Option<Value>,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let app = app.clone();
    tokio::spawn(async move { call(&app, method, &uri, body).await })
}

fn patch_uri(index: &str, id: &str, create_if_not_exists: Option<bool>) -> String {
    match create_if_not_exists {
        Some(create) => format!("/1/indexes/{index}/{id}/partial?createIfNotExists={create}"),
        None => format!("/1/indexes/{index}/{id}/partial"),
    }
}

/// The stock client's saveObject: POST to the index, objectID in the body.
async fn save(app: &Router, index: &str, record: Value) {
    let (status, body) = call(
        app,
        Method::POST,
        &format!("/1/indexes/{index}"),
        Some(record),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "save: {body}");
}

async fn patch(app: &Router, index: &str, id: &str, body: Value) {
    let (status, answer) = call(app, Method::POST, &patch_uri(index, id, None), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "patch: {answer}");
}

/// The stored record without its identifier fields.
fn record(state: &AppState, index: &str, id: &str) -> Option<Value> {
    state
        .manager
        .get_document(index, id)
        .unwrap()
        .map(|document| {
            let mut json = document.to_json();
            let object = json.as_object_mut().unwrap();
            object.remove("_id");
            object.remove("objectID");
            json
        })
}

/// `waitForTask` on the task an answer names: it must read published.
async fn wait_published(app: &Router, index: &str, answer: &Value) {
    let task = format!("/1/indexes/{index}/task/{}", answer["taskID"]);
    tokio::time::timeout(Duration::from_secs(10), async {
        while call(app, Method::GET, &task, None).await.1["status"] != "published" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("task of {answer} publishes"));
}

fn task_count(state: &AppState, index: &str) -> usize {
    state.manager.tenant_tasks_snapshot_for_test(index).len()
}

/// Wait until the index lists `count` tasks or the request has answered (a
/// request refused before admission never gets a task).
async fn wait_for_task_or_answer(
    state: &AppState,
    index: &str,
    count: usize,
    request: &tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while task_count(state, index) < count && !request.is_finished() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the request reaches the write queue");
}

/// Park the index's writer in the commit of one unrelated record. Writes sent
/// meanwhile queue up and commit together once the sender is dropped.
async fn hold_commits(
    fixture: &Fixture,
    index: &str,
) -> (
    impl Drop,
    std::sync::mpsc::Sender<()>,
    tokio::task::JoinHandle<(StatusCode, Value)>,
) {
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let entered = Arc::new(tokio::sync::Notify::new());
    let hook_entered = Arc::clone(&entered);
    let hook = fixture
        .state
        .manager
        .set_before_tantivy_commit_hook_for_test(
            index,
            Arc::new(move |_| {
                hook_entered.notify_one();
                // Once the sender is dropped every later commit passes at once.
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recv();
            }),
        );
    let blocker = spawn_call(
        &fixture.app,
        Method::POST,
        format!("/1/indexes/{index}"),
        Some(json!({"objectID": "commit-holder"})),
    );
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("the holder write reaches its commit");
    (hook, release, blocker)
}

/// Send each request once the one before it has its task, with one earlier
/// commit held, then release it. Returns the answers in send order.
async fn in_one_queue_batch(
    fixture: &Fixture,
    index: &str,
    requests: Vec<(Method, String, Option<Value>)>,
) -> Vec<(StatusCode, Value)> {
    let (hook, release, blocker) = hold_commits(fixture, index).await;
    let mut expected = task_count(&fixture.state, index);
    let mut handles = Vec::new();
    for (method, uri, body) in requests {
        let handle = spawn_call(&fixture.app, method, uri, body);
        expected += 1;
        wait_for_task_or_answer(&fixture.state, index, expected, &handle).await;
        handles.push(handle);
    }
    drop(release);
    let (status, body) = blocker.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "holder write: {body}");
    let mut answers = Vec::new();
    for handle in handles {
        answers.push(handle.await.unwrap());
    }
    drop(hook);
    answers
}

/// Two partialUpdateObject calls on different attributes of one record, sent
/// together 200 times: every round keeps both fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_partial_updates_of_one_record_keep_both_fields() {
    let f = fixture();
    let index = "overlap_fields";
    save(&f.app, index, json!({"objectID": "rec", "seed": true})).await;
    let mut lost = Vec::new();
    for round in 0..ROUNDS {
        let first = spawn_call(
            &f.app,
            Method::POST,
            patch_uri(index, "rec", None),
            Some(json!({"a": round})),
        );
        let second = spawn_call(
            &f.app,
            Method::POST,
            patch_uri(index, "rec", None),
            Some(json!({"b": round})),
        );
        for answer in [first.await.unwrap(), second.await.unwrap()] {
            assert_eq!(answer.0, StatusCode::OK, "round {round}: {}", answer.1);
        }
        let stored = record(&f.state, index, "rec").unwrap();
        if stored["a"] != json!(round) || stored["b"] != json!(round) {
            lost.push((round, stored));
        }
    }
    assert!(
        lost.is_empty(),
        "{} of {ROUNDS} rounds lost a field; first: {:?}",
        lost.len(),
        lost.first()
    );
}

/// Two Increment calls on one counter, sent together 200 times: every round
/// adds 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_increments_add_both() {
    let f = fixture();
    let index = "overlap_increments";
    save(&f.app, index, json!({"objectID": "rec", "count": 0})).await;
    let increment = json!({"count": {"_operation": "Increment", "value": 1}});
    let mut short = Vec::new();
    let mut before = 0;
    for round in 0..ROUNDS {
        let first = spawn_call(
            &f.app,
            Method::POST,
            patch_uri(index, "rec", None),
            Some(increment.clone()),
        );
        let second = spawn_call(
            &f.app,
            Method::POST,
            patch_uri(index, "rec", None),
            Some(increment.clone()),
        );
        for answer in [first.await.unwrap(), second.await.unwrap()] {
            assert_eq!(answer.0, StatusCode::OK, "round {round}: {}", answer.1);
        }
        let after = record(&f.state, index, "rec").unwrap()["count"]
            .as_i64()
            .unwrap();
        if after != before + 2 {
            short.push((round, after - before));
        }
        before = after;
    }
    assert!(
        short.is_empty(),
        "{} of {ROUNDS} rounds did not add 2; first (round, added): {:?}",
        short.len(),
        short.first()
    );
}

/// A patch queued behind an unpublished saveObject of the same record lands
/// on top of that save; a save queued behind a patch replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_queued_behind_an_unpublished_save_lands_on_it() {
    let f = fixture();
    let index = "patch_after_save";
    save(&f.app, index, json!({"objectID": "rec", "x": 0})).await;
    let answers = in_one_queue_batch(
        &f,
        index,
        vec![
            (
                Method::POST,
                format!("/1/indexes/{index}"),
                Some(json!({"objectID": "rec", "y": 1})),
            ),
            (
                Method::POST,
                patch_uri(index, "rec", None),
                Some(json!({"z": 2})),
            ),
        ],
    )
    .await;
    assert_eq!(answers[0].0, StatusCode::CREATED, "{}", answers[0].1);
    assert_eq!(answers[1].0, StatusCode::OK, "{}", answers[1].1);
    assert_eq!(
        record(&f.state, index, "rec"),
        Some(json!({"y": 1, "z": 2})),
        "the patch must merge onto the save queued before it"
    );

    // Guard: a save queued behind a patch replaces the patched record.
    let answers = in_one_queue_batch(
        &f,
        index,
        vec![
            (
                Method::POST,
                patch_uri(index, "rec", None),
                Some(json!({"w": 3})),
            ),
            (
                Method::POST,
                format!("/1/indexes/{index}"),
                Some(json!({"objectID": "rec", "v": 4})),
            ),
        ],
    )
    .await;
    assert_eq!(answers[0].0, StatusCode::OK, "{}", answers[0].1);
    assert_eq!(answers[1].0, StatusCode::CREATED, "{}", answers[1].1);
    assert_eq!(record(&f.state, index, "rec"), Some(json!({"v": 4})));
}

/// Delete then patch in one queue batch: the patch sees the delete, so it
/// creates the record from the patch alone with createIfNotExists true and
/// is ignored with false.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_then_patch_in_one_queue_batch_sees_the_delete() {
    let f = fixture();
    let index = "delete_then_patch";
    for (id, create, expected) in [
        ("created", None, Some(json!({"z": 2}))),
        ("ignored", Some(false), None),
    ] {
        save(&f.app, index, json!({"objectID": id, "x": 0})).await;
        let answers = in_one_queue_batch(
            &f,
            index,
            vec![
                (Method::DELETE, format!("/1/indexes/{index}/{id}"), None),
                (
                    Method::POST,
                    patch_uri(index, id, create),
                    Some(json!({"z": 2})),
                ),
            ],
        )
        .await;
        assert_eq!(answers[0].0, StatusCode::OK, "{id}: {}", answers[0].1);
        assert_eq!(answers[1].0, StatusCode::OK, "{id}: {}", answers[1].1);
        assert_eq!(record(&f.state, index, id), expected, "{id}");
    }
}

/// createIfNotExists=false on a missing record answers 200 with a task, on
/// the single and the batch call, and creates nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_record_without_create_answers_200_with_a_task() {
    let f = fixture();
    let index = "missing_no_create";
    save(&f.app, index, json!({"objectID": "other"})).await;
    let (status, body) = call(
        &f.app,
        Method::POST,
        &patch_uri(index, "absent", Some(false)),
        Some(json!({"z": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "single call: {body}");
    assert!(body["taskID"].is_i64(), "single call: {body}");
    wait_published(&f.app, index, &body).await;
    let (status, body) = call(
        &f.app,
        Method::POST,
        &format!("/1/indexes/{index}/batch"),
        Some(json!({"requests": [
            {"action": "partialUpdateObjectNoCreate", "body": {"objectID": "absent", "z": 1}},
            {"action": "partialUpdateObject", "createIfNotExists": false, "body": {"objectID": "absent2", "z": 1}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "batch call: {body}");
    assert!(body["taskID"].is_i64(), "batch call: {body}");
    wait_published(&f.app, index, &body).await;
    assert_eq!(record(&f.state, index, "absent"), None);
    assert_eq!(record(&f.state, index, "absent2"), None);
}

/// Two patches give the same record whether they share a commit or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_patches_give_the_same_record_in_one_commit_or_two() {
    let f = fixture();
    let increment = |value: Value| json!({"_operation": "Increment", "value": value});
    let add = |value: Value| json!({"_operation": "Add", "value": value});
    let cases = [
        (
            "integer",
            json!({"n": 1}),
            json!({"n": increment(json!(2))}),
            json!({"n": increment(json!(3))}),
        ),
        (
            "float",
            json!({"f": 1.25}),
            json!({"f": increment(json!(0.5))}),
            json!({"f": increment(json!(0.25))}),
        ),
        (
            "null",
            json!({"a": null, "b": 1}),
            json!({"b": null}),
            json!({"c": null}),
        ),
        (
            "nested",
            json!({"o": {"k": 1, "deep": {"x": [1, 2]}}}),
            json!({"o": {"k": 2}}),
            json!({"p": {"deep": {"y": "z"}}}),
        ),
        (
            "array",
            json!({"tags": ["a"]}),
            json!({"tags": add(json!("b"))}),
            json!({"tags": add(json!("c")), "more": [1, "two", null]}),
        ),
    ];
    for (name, seed, first, second) in cases {
        let separate = format!("shape_separate_{name}");
        let together = format!("shape_together_{name}");
        let mut seeded = seed.clone();
        seeded["objectID"] = json!("rec");
        save(&f.app, &separate, seeded.clone()).await;
        save(&f.app, &together, seeded).await;
        patch(&f.app, &separate, "rec", first.clone()).await;
        patch(&f.app, &separate, "rec", second.clone()).await;
        let answers = in_one_queue_batch(
            &f,
            &together,
            vec![
                (Method::POST, patch_uri(&together, "rec", None), Some(first)),
                (
                    Method::POST,
                    patch_uri(&together, "rec", None),
                    Some(second),
                ),
            ],
        )
        .await;
        for (status, body) in answers {
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
        }
        let expected = record(&f.state, &separate, "rec");
        assert!(expected.is_some(), "{name}");
        assert_eq!(
            record(&f.state, &together, "rec"),
            expected,
            "{name}: one commit and two commits must store the same record"
        );
    }
}

/// The `_vectors` case of the test above: the record keeps its vector the
/// same way whether the two patches share a commit or not.
#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_patches_of_a_record_with_vectors_match_in_one_commit_or_two() {
    let f = fixture();
    let mut results = Vec::new();
    for index in ["vectors_separate", "vectors_together"] {
        let (status, body) = call(
            &f.app,
            Method::PUT,
            &format!("/1/indexes/{index}/settings"),
            Some(json!({"embedders": {"test": {"source": "userProvided", "dimensions": 3}}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        save(
            &f.app,
            index,
            json!({"objectID": "rec", "title": "t0", "_vectors": {"test": [0.1, 0.2, 0.3]}}),
        )
        .await;
    }
    patch(&f.app, "vectors_separate", "rec", json!({"title": "t1"})).await;
    patch(&f.app, "vectors_separate", "rec", json!({"extra": 2})).await;
    let answers = in_one_queue_batch(
        &f,
        "vectors_together",
        vec![
            (
                Method::POST,
                patch_uri("vectors_together", "rec", None),
                Some(json!({"title": "t1"})),
            ),
            (
                Method::POST,
                patch_uri("vectors_together", "rec", None),
                Some(json!({"extra": 2})),
            ),
        ],
    )
    .await;
    for (status, body) in answers {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for index in ["vectors_separate", "vectors_together"] {
        // The stored record holds no `_vectors`; the vector index holds them.
        let vector = f
            .state
            .manager
            .get_vector_index(index)
            .map(|vectors| vectors.read().unwrap().get("rec").unwrap());
        results.push((record(&f.state, index, "rec"), vector));
    }
    assert_eq!(results[0], results[1], "{results:?}");
}

/// An oversize merged record answers 400 with the record-size message and
/// applies nothing from its request: not the save and not the delete of other
/// records in the same batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversize_merged_record_applies_nothing_from_its_request() {
    let f = fixture();
    let index = "oversize_patch";
    let big = "x".repeat(60_000);
    let more = "y".repeat(60_000);
    save(&f.app, index, json!({"objectID": "saved", "v": 1})).await;
    save(&f.app, index, json!({"objectID": "deleted", "d": 1})).await;
    save(&f.app, index, json!({"objectID": "patched", "big": big})).await;
    let merged_size = serde_json::to_vec(&json!({"big": big, "more": more}))
        .unwrap()
        .len();
    let (status, body) = call(
        &f.app,
        Method::POST,
        &format!("/1/indexes/{index}/batch"),
        Some(json!({"requests": [
            {"action": "updateObject", "body": {"objectID": "saved", "v": 2}},
            {"action": "deleteObject", "body": {"objectID": "deleted"}},
            {"action": "partialUpdateObject", "body": {"objectID": "patched", "more": more}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({
            "message": format!("Record at the position 2 objectID=patched is too big size={merged_size}/100000 bytes. Please have a look at {SIZE_HELP}"),
            "status": 400,
        })
    );
    assert_eq!(record(&f.state, index, "saved"), Some(json!({"v": 1})));
    assert_eq!(record(&f.state, index, "deleted"), Some(json!({"d": 1})));
    assert_eq!(
        record(&f.state, index, "patched"),
        Some(json!({"big": big}))
    );

    // The single call answers the same refusal without a position.
    let (status, body) = call(
        &f.app,
        Method::POST,
        &patch_uri(index, "patched", None),
        Some(json!({"more": more})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({
            "message": format!("Record is too big size={merged_size}/100000 bytes. Please have a look at {SIZE_HELP}"),
            "status": 400,
        })
    );
    assert_eq!(
        record(&f.state, index, "patched"),
        Some(json!({"big": big}))
    );
}

/// A refused request that saves B, followed in the same queue batch by a
/// patch of B: the patch merges onto the published B, never onto the refused
/// save.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_after_a_refused_save_in_one_queue_batch_ignores_the_refused_save() {
    let f = fixture();
    let index = "refused_then_patch";
    save(&f.app, index, json!({"objectID": "b", "v": 1})).await;
    save(
        &f.app,
        index,
        json!({"objectID": "c", "big": "x".repeat(60_000)}),
    )
    .await;
    let answers = in_one_queue_batch(
        &f,
        index,
        vec![
            (
                Method::POST,
                format!("/1/indexes/{index}/batch"),
                Some(json!({"requests": [
                    {"action": "updateObject", "body": {"objectID": "b", "v": 2}},
                    {"action": "partialUpdateObject", "body": {"objectID": "c", "more": "y".repeat(60_000)}}
                ]})),
            ),
            (Method::POST, patch_uri(index, "b", None), Some(json!({"w": 1}))),
        ],
    )
    .await;
    assert_eq!(answers[0].0, StatusCode::BAD_REQUEST, "{}", answers[0].1);
    assert_eq!(answers[1].0, StatusCode::OK, "{}", answers[1].1);
    assert_eq!(record(&f.state, index, "b"), Some(json!({"v": 1, "w": 1})));
}

/// One batch request "patch A, save A, patch A" leaves the save plus the
/// second patch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_save_patch_in_one_request_keeps_the_save_and_the_last_patch() {
    let f = fixture();
    let index = "patch_save_patch";
    save(&f.app, index, json!({"objectID": "a", "x": 0})).await;
    let (status, body) = call(
        &f.app,
        Method::POST,
        &format!("/1/indexes/{index}/batch"),
        Some(json!({"requests": [
            {"action": "partialUpdateObject", "body": {"objectID": "a", "p1": 1}},
            {"action": "updateObject", "body": {"objectID": "a", "s": 1}},
            {"action": "partialUpdateObject", "body": {"objectID": "a", "p2": 1}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(record(&f.state, index, "a"), Some(json!({"s": 1, "p2": 1})));
}

/// A patch whose merged record cannot be converted answers 400 naming it and
/// keeps the earlier version of the record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_whose_record_fails_conversion_keeps_the_earlier_version() {
    let f = fixture();
    let index = "poison_patch";
    save(
        &f.app,
        index,
        json!({"objectID": "poison-patch", "title": "old"}),
    )
    .await;
    let _poison = flapjack::index::document::panic_on_conversion_for_test("poison-patch");
    let (status, body) = call(
        &f.app,
        Method::POST,
        &patch_uri(index, "poison-patch", None),
        Some(json!({"title": "new"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("poison-patch"),
        "{body}"
    );
    assert_eq!(
        record(&f.state, index, "poison-patch"),
        Some(json!({"title": "old"}))
    );
}

/// A peer applying the primary's log holds the primary's merged record: the
/// log carries each patch as the upsert of its whole merged record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_applying_the_log_holds_the_merged_record() {
    let f = fixture();
    let index = "peer_copy";
    save(
        &f.app,
        index,
        json!({"objectID": "rec", "count": 0, "keep": 1}),
    )
    .await;
    for body in [
        json!({"count": {"_operation": "Increment", "value": 1}}),
        json!({"count": {"_operation": "Increment", "value": 1}}),
        json!({"added": true}),
    ] {
        patch(&f.app, index, "rec", body).await;
    }
    let ops = f
        .state
        .manager
        .get_oplog(index)
        .unwrap()
        .read_since(0)
        .unwrap();
    let peer_dir = TempDir::new().unwrap();
    let peer = flapjack::IndexManager::new(peer_dir.path());
    crate::handlers::internal::apply_ops_to_manager(&peer, index, &ops)
        .await
        .unwrap();
    let primary = record(&f.state, index, "rec");
    assert_eq!(primary, Some(json!({"count": 2, "keep": 1, "added": true})));
    let copy = peer.get_document(index, "rec").unwrap().map(|document| {
        let mut json = document.to_json();
        let object = json.as_object_mut().unwrap();
        object.remove("_id");
        object.remove("objectID");
        json
    });
    assert_eq!(copy, primary);
}

/// A standard replica holds the primary's merged record after increments
/// sent one after another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standard_replica_holds_the_primary_record_after_increments() {
    let f = fixture();
    let (status, body) = call(
        &f.app,
        Method::PUT,
        "/1/indexes/replica_primary/settings",
        Some(json!({"replicas": ["replica_primary_std"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The client waits for the settings task before writing.
    wait_published(&f.app, "replica_primary", &body).await;
    save(
        &f.app,
        "replica_primary",
        json!({"objectID": "rec", "count": 0}),
    )
    .await;
    for _ in 0..3 {
        patch(
            &f.app,
            "replica_primary",
            "rec",
            json!({"count": {"_operation": "Increment", "value": 1}}),
        )
        .await;
    }
    assert_eq!(
        record(&f.state, "replica_primary", "rec"),
        Some(json!({"count": 3}))
    );
    assert_eq!(
        record(&f.state, "replica_primary_std", "rec"),
        record(&f.state, "replica_primary", "rec")
    );
}

async fn batch(app: &Router, index: &str, requests: Value) -> (StatusCode, Value) {
    call(
        app,
        Method::POST,
        &format!("/1/indexes/{index}/batch"),
        Some(json!({ "requests": requests })),
    )
    .await
}

/// One request that deletes or saves a record and then patches it applies in
/// order on the write thread, and writes each record once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_request_deletes_or_saves_then_patches_in_order() {
    let f = fixture();
    let index = "in_request_order";
    for id in ["deleted", "gone", "saved"] {
        save(&f.app, index, json!({"objectID": id, "old": true})).await;
    }
    let (status, body) = batch(
        &f.app,
        index,
        json!([
            {"action": "deleteObject", "body": {"objectID": "deleted"}},
            {"action": "partialUpdateObject", "body": {"objectID": "deleted", "p": 1}},
            {"action": "deleteObject", "body": {"objectID": "gone"}},
            {"action": "partialUpdateObjectNoCreate", "body": {"objectID": "gone", "p": 1}},
            {"action": "updateObject", "body": {"objectID": "saved", "s": 1}},
            {"action": "partialUpdateObject", "body": {"objectID": "saved", "p": 1}},
            {"action": "partialUpdateObject", "body": {"objectID": "saved", "q": 2}}
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(record(&f.state, index, "deleted"), Some(json!({"p": 1})));
    assert_eq!(record(&f.state, index, "gone"), None);
    assert_eq!(
        record(&f.state, index, "saved"),
        Some(json!({"s": 1, "p": 1, "q": 2}))
    );
    let (status, hits) = call(
        &f.app,
        Method::POST,
        &format!("/1/indexes/{index}/query"),
        Some(json!({"query": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{hits}");
    assert_eq!(hits["nbHits"], json!(2), "each record once: {hits}");

    // A patch merged onto a save in the same request is held to the record
    // limit by the write thread, which names the patch's position.
    let (status, body) = batch(
        &f.app,
        index,
        json!([
            {"action": "updateObject", "body": {"objectID": "saved", "big": "x".repeat(60_000)}},
            {"action": "partialUpdateObject", "body": {"objectID": "saved", "more": "y".repeat(60_000)}}
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("Record at the position 1 objectID=saved is too big size="),
        "{body}"
    );
    assert_eq!(
        record(&f.state, index, "saved"),
        Some(json!({"s": 1, "p": 1, "q": 2}))
    );
}

/// A clear, then a patch: the patch never sees the cleared record, whether
/// the clear is its own request or earlier in the same batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_after_a_clear_does_not_see_the_cleared_record() {
    let f = fixture();
    let index = "clear_then_patch";
    save(&f.app, index, json!({"objectID": "a", "old": true})).await;
    let (status, body) = call(
        &f.app,
        Method::POST,
        &format!("/1/indexes/{index}/clear"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &f.app,
        Method::POST,
        &patch_uri(index, "a", Some(false)),
        Some(json!({"p": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(record(&f.state, index, "a"), None);

    save(&f.app, index, json!({"objectID": "a", "old": true})).await;
    let (status, body) = batch(
        &f.app,
        index,
        json!([
            {"action": "clear", "body": {}},
            {"action": "partialUpdateObject", "body": {"objectID": "a", "p": 1}}
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(record(&f.state, index, "a"), Some(json!({"p": 1})));
}

/// A no-create patch queued behind an unpublished save of a new record
/// lands on that save.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_create_patch_behind_an_unpublished_save_of_a_new_record_lands_on_it() {
    let f = fixture();
    let index = "no_create_after_new_save";
    save(&f.app, index, json!({"objectID": "other"})).await;
    let answers = in_one_queue_batch(
        &f,
        index,
        vec![
            (
                Method::POST,
                format!("/1/indexes/{index}"),
                Some(json!({"objectID": "new", "s": 1})),
            ),
            (
                Method::POST,
                patch_uri(index, "new", Some(false)),
                Some(json!({"p": 1})),
            ),
        ],
    )
    .await;
    assert_eq!(answers[0].0, StatusCode::CREATED, "{}", answers[0].1);
    assert_eq!(answers[1].0, StatusCode::OK, "{}", answers[1].1);
    assert_eq!(
        record(&f.state, index, "new"),
        Some(json!({"s": 1, "p": 1}))
    );
}
