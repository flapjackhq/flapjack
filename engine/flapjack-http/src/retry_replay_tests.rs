//! Real save/replay paths, including lost replies and a lagging replacement.
use crate::test_helpers::{
    build_test_router_for_state, EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX,
};
use axum::{
    http::{Method, StatusCode},
    Router,
};
use flapjack::index::ha_log::HaLogConfig;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

#[path = "retry_query_recovery_tests.rs"]
mod query_recovery;

#[derive(Clone)]
struct Node {
    state: Arc<crate::handlers::AppState>,
    app: Router,
    key: &'static str,
}
async fn node(root: &tempfile::TempDir, key: &'static str) -> Node {
    node_at(root.path(), root, key).await
}
async fn node_at(root: &std::path::Path, aux: &tempfile::TempDir, key: &'static str) -> Node {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    let state = TestStateBuilder::at_path(root)
        .with_analytics()
        .build_shared();
    if root.join("docs").exists() {
        state.manager.get_or_load("docs").unwrap();
    } else {
        state.manager.create_tenant("docs").unwrap();
    }
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.poll_interval = Duration::from_secs(3600);
    config.prepare_registrations(root).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        &root.join("keys"),
        key,
    ));
    let app = build_test_router_for_state(state.clone(), aux, Some(keys), root);
    Node { state, app, key }
}
async fn raw_call(n: &Node, path: &str, id: Option<&str>, body: Value) -> (StatusCode, Value) {
    raw_method(n, Method::POST, path, id, body).await
}
async fn raw_method(
    n: &Node,
    method: Method,
    path: &str,
    id: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut headers = vec![
        ("x-algolia-application-id", "flapjack"),
        ("x-algolia-api-key", n.key),
    ];
    if let Some(id) = id {
        headers.push(("request-id", id));
    }
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        crate::test_helpers::send_request_with_headers(
            &n.app,
            method,
            path,
            Some(body),
            &headers,
            None,
        ),
    )
    .await
    .unwrap();
    let status = response.status();
    let body = crate::test_helpers::body_json(response).await;
    (status, body)
}
async fn call(n: &Node, path: &str, id: Option<&str>, body: Value) -> (StatusCode, Value) {
    let (status, body) = raw_call(n, path, id, body).await;
    if status.is_success() {
        if let Some(number) = body["taskID"].as_i64() {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let response = crate::test_helpers::send_request_with_headers(
                        &n.app,
                        Method::GET,
                        &format!("/1/indexes/docs/task/{number}"),
                        None,
                        &[
                            ("x-algolia-application-id", "flapjack"),
                            ("x-algolia-api-key", n.key),
                        ],
                        None,
                    )
                    .await;
                    assert_eq!(
                        response.status(),
                        StatusCode::OK,
                        "saved task must remain readable"
                    );
                    let task = crate::test_helpers::body_json(response).await;
                    if task["status"] == "published" {
                        break;
                    }
                    assert_eq!(task["status"], "notPublished");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("acknowledged task must publish before reading");
        }
    }
    (status, body)
}
fn increment() -> Value {
    json!({"count":{"_operation":"Increment","value":1}})
}
fn count(n: &Node) -> i64 {
    n.state
        .manager
        .get_document("docs", "counter")
        .unwrap()
        .unwrap()
        .to_json()["count"]
        .as_i64()
        .unwrap()
}
async fn patch(n: &Node, id: &str) -> (StatusCode, Value) {
    call(n, PATCH, Some(id), increment()).await
}
async fn promote(n: &Node, number: u64) {
    let answer = call(
        n,
        "/internal/ha/promote",
        None,
        json!({"tenant_id":"docs","promotion_number":number}),
    )
    .await;
    assert_eq!(
        answer.0,
        StatusCode::OK,
        "promotion reply={:?}; status={:?}",
        answer.1,
        n.state.manager.ha_log().unwrap().status("docs").await
    );
}
fn tasks(n: &Node) -> usize {
    n.state.manager.tenant_tasks_snapshot_for_test("docs").len()
}
const BATCH: &str = "/1/indexes/docs/batch";
const PATCH: &str = "/1/indexes/docs/counter/partial";
async fn measure(n: &Node) {
    let initial = n.state.manager.tenant_durable_doc_count("docs").unwrap() as usize;
    let mut loaded = 0;
    for total in [3_000_000usize, 5_000_000] {
        while loaded < total - initial {
            assert!(
                fs2::available_space(&n.state.manager.base_path).unwrap()
                    >= 58 * 1024 * 1024 * 1024,
                "PAUSED FOR DISK"
            );
            let end = (loaded + 10_000).min(total - initial);
            let requests: Vec<_> = (loaded..end)
                .map(|i| json!({"action":"addObject","body":{"objectID":format!("load-{i}"),"value":i}}))
                .collect();
            assert_eq!(
                call(n, BATCH, Some("bulk-load"), json!({"requests":requests}))
                    .await
                    .0,
                StatusCode::OK
            );
            loaded = end;
            if loaded % 500_000 < 10_000 {
                eprintln!("R19_SAVE_BENCH loaded={loaded}");
            }
        }
        assert_eq!(
            n.state.manager.tenant_durable_doc_count("docs").unwrap(),
            total as u64
        );
        let before = count(n);
        let mut off = Duration::ZERO;
        let mut on = Duration::ZERO;
        for (round, enabled) in [false, true, true, false].into_iter().enumerate() {
            let _mode = EnvVarRestoreGuard::set(
                "FLAPJACK_HA_RETRY_RESULTS",
                if enabled { "1" } else { "0" },
            );
            let start = std::time::Instant::now();
            for i in 0..128 {
                assert_eq!(
                    patch(n, &format!("bench-{total}-{round}-{i}")).await.0,
                    StatusCode::OK
                );
            }
            if enabled {
                on += start.elapsed();
            } else {
                off += start.elapsed();
            }
        }
        assert_eq!(count(n), before + 512);
        let ratio = on.as_secs_f64() / off.as_secs_f64();
        eprintln!(
            "R19_SAVE_BENCH records={total} off_ms={} on_ms={} ratio={ratio}",
            off.as_millis(),
            on.as_millis()
        );
        assert!(ratio <= 1.02, "save overhead exceeds 2%: {ratio}");
    }
}
#[path = "retry_partial_tests.rs"]
mod partial_completion;
#[path = "retry_pipeline_receipts_tests.rs"]
mod pipeline_receipts;
#[path = "retry_receipt_tests.rs"]
mod receipt_completion;
#[path = "retry_split_task_poll_tests.rs"]
mod split_task_poll;
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn lost_published_reply_reuses_request_id_without_incrementing_twice() {
    let _env = ENV_MUTEX.lock().unwrap();
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _guards = environment(&server.uri());
    let a = node(&root_a, "retry-admin-a").await;
    promote(&a, 1).await;
    a.state
        .manager
        .add_documents_durable(
            "docs",
            vec![flapjack::Document::from_json(&json!({"objectID":"counter","count":0})).unwrap()],
        )
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(patch(&a, "off").await.0, StatusCode::OK);
    }
    assert_eq!(count(&a), 2, "default-off preserves main's two saves");
    let _on = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let b = node(&root_b, "retry-admin-b").await;
    assert_eq!(count(&b), 2);
    let first = patch(&a, "repeat").await;
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(patch(&a, "repeat").await, first);
    assert_eq!(count(&a), 3, "a published request may apply only once");
    assert_eq!(count(&b), 2, "replacement is behind when promotion begins");
    assert_eq!(patch(&b, "repeat").await.0, StatusCode::SERVICE_UNAVAILABLE);
    promote(&b, 2).await;
    let (old, new) = tokio::join!(
        raw_call(&a, PATCH, Some("repeat"), increment()),
        patch(&b, "repeat")
    );
    assert!(old == first || old.0 == StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(new, first);
    assert_eq!(count(&b), 3);
    let other = json!({"count":{"_operation":"Increment","value":2}});
    let chunk = call(&b, PATCH, Some("repeat"), other.clone()).await;
    assert_eq!(chunk.0, StatusCode::OK);
    assert_ne!(chunk.1["taskID"], first.1["taskID"]);
    assert_eq!(call(&b, PATCH, Some("repeat"), other).await, chunk);
    assert_eq!(patch(&b, "repeat").await, first);
    let (left, right) = tokio::join!(patch(&b, "left"), patch(&b, "right"));
    assert_eq!((left.0, right.0), (StatusCode::OK, StatusCode::OK));
    assert_ne!(left.1["taskID"], right.1["taskID"]);
    assert_eq!(count(&b), 7, "equal saves with different IDs both count");
    let batch = json!({"requests":[{"action":"partialUpdateObject","body":{"objectID":"counter","count":{"_operation":"Increment","value":1}}},{"action":"partialUpdateObject","body":{"objectID":"counter","count":{"_operation":"Increment","value":1}}}]});
    let saved = call(&b, BATCH, Some("batch"), batch.clone()).await;
    assert_eq!(saved.0, StatusCode::OK);
    assert_eq!(saved.1["objectIDs"], json!(["counter", "counter"]));
    assert_eq!(call(&b, BATCH, Some("batch"), batch.clone()).await, saved);
    assert_eq!(count(&b), 9);
    let query = call(
        &b,
        &format!("{PATCH}?x-algolia-request-id=query"),
        None,
        increment(),
    )
    .await;
    assert_eq!(patch(&b, "query").await, query);
    assert_eq!(count(&b), 10);
    for bad in ["".to_owned(), "x".repeat(129)] {
        assert_eq!(
            call(&b, PATCH, Some(&bad), increment()).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(patch(&b, &"x".repeat(128)).await.0, StatusCode::OK);
    let oplog = b.state.manager.get_existing_oplog("docs").unwrap().unwrap();
    let gate = root_b.path().join("before-log");
    let _gate = EnvVarRestoreGuard::set("FLAPJACK_HA_TEST_DOCUMENT_GATE", gate.to_str().unwrap());
    let sequence = oplog.committed_seq().unwrap();
    let before = tasks(&b);
    let usage = receipt_completion::indexed(&b);
    let copy = b.clone();
    let sender = tokio::spawn(async move { receipt_completion::put(&copy).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while !gate.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(tasks(&b), before + 1);
    assert_eq!(oplog.committed_seq().unwrap(), sequence);
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    std::fs::write(gate.with_extension("release"), b"release").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while receipt_completion::indexed(&b) != usage + 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("disconnected save is counted without a retry");
    let (answer, replay) = tokio::join!(receipt_completion::put(&b), receipt_completion::put(&b));
    assert_eq!(answer, replay);
    assert_eq!(answer.0, StatusCode::OK);
    assert_eq!(receipt_completion::indexed(&b), usage + 1);
    assert_eq!(tasks(&b), before + 1);
    assert_eq!(count(&b), 12);
    a.state.manager.graceful_shutdown().await;
    b.state.manager.graceful_shutdown().await;
    drop(b);
    let restarted = node(&root_b, "retry-admin-b").await;
    assert_eq!(call(&restarted, BATCH, Some("batch"), batch).await, saved);
    assert_eq!(count(&restarted), 12);
    for _ in 0..2 {
        let answer = call(&restarted, PATCH, None, increment()).await;
        assert_eq!(answer.0, StatusCode::OK);
    }
    assert_eq!(count(&restarted), 14);
    let auto_body = json!({"requests":[{"action":"addObject","body":{"title":"automatic"}}]});
    let auto = call(&restarted, BATCH, Some("auto"), auto_body.clone()).await;
    assert_eq!(auto.0, StatusCode::OK);
    restarted.state.manager.graceful_shutdown().await;
    drop(restarted);
    let restarted = node(&root_b, "retry-admin-b").await;
    assert_eq!(call(&restarted, BATCH, Some("auto"), auto_body).await, auto);
    let id = auto.1["objectIDs"][0].as_str().unwrap();
    assert_eq!(
        restarted
            .state
            .manager
            .get_document("docs", id)
            .unwrap()
            .unwrap()
            .to_json()["title"],
        "automatic"
    );
    receipt_completion::bulk(&restarted).await;
    receipt_completion::answers(&restarted).await;
    receipt_completion::eviction(&restarted).await;
    if std::env::var("R19_RETRY_BENCH").as_deref() == Ok("1") {
        measure(&restarted).await;
    }
    restarted.state.manager.graceful_shutdown().await;
}

fn environment(endpoint: &str) -> Vec<EnvVarRestoreGuard> {
    vec![
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::remove("FLAPJACK_HA_RETRY_RESULTS"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "0"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", endpoint),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "retry-results"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"retry-docs"}"#),
    ]
}

#[path = "retry_task_retention_tests.rs"]
mod task_retention;
