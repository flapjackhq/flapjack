//! A real delete task crosses uploaded objects; recovery keeps main's liveness.
use super::*;
use std::{
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};
use wiremock::{Mock, ResponseTemplate};
const QUERY: &str = "/1/indexes/docs/deleteByQuery";
fn query() -> Value {
    json!({"filters":"count = 0"})
}
fn object_id(n: usize) -> String {
    format!("{n:08}-{}", "d".repeat(471))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torn_query_writer_child() {
    let Ok(root) = std::env::var("R19_QUERY_WRITER_ROOT") else {
        return;
    };
    let aux = tempfile::tempdir().unwrap();
    let n = node_at(std::path::Path::new(&root), &aux, "retry-admin-a").await;
    let _ = raw_call(&n, QUERY, Some("query-cut"), query()).await;
    std::future::pending::<()>().await;
}

#[test]
#[serial_test::serial]
fn retry_torn_query_answers_like_main_on_a_healthy_promoted_writer() {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(exercise());
}
async fn exercise() {
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&server.uri());
    let _on = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let _pipeline = EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1");
    let root = tempfile::tempdir().unwrap();
    let follower = tempfile::tempdir().unwrap();
    let n = node(&root, "retry-admin-a").await;
    promote(&n, 1).await;
    // Legal 480-byte IDs make delete rows themselves exceed the real 8-MiB
    // object limit; no loader hook or artificial split replaces the uploader.
    for batch in 0..20 {
        let requests: Vec<_> = (batch * 1000..(batch + 1) * 1000)
            .map(|i| json!({"action":"addObject","body":{"objectID":object_id(i),"count":0}}))
            .collect();
        assert_eq!(
            call(&n, BATCH, None, json!({"requests":requests})).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        n.state.manager.tenant_durable_doc_count("docs").unwrap(),
        20_000
    );
    n.state.manager.graceful_shutdown().await;
    drop(n);
    let b = node(&follower, "retry-admin-b").await;
    let reached = Arc::new(AtomicBool::new(false));
    let signal = reached.clone();
    let released = Arc::new(AtomicBool::new(false));
    let active = released.clone();
    let later = partial_completion::after_first_retry_chunk();
    Mock::given(move |r: &wiremock::Request| !active.load(Ordering::Acquire) && later(r))
        .respond_with(move |_: &wiremock::Request| {
            signal.store(true, Ordering::Release);
            ResponseTemplate::new(503)
        })
        .with_priority(1)
        .mount(&server)
        .await;
    let name = format!(
        "{}::torn_query_writer_child",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = partial_completion::Writer(
        Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture"])
            .env("R19_QUERY_WRITER_ROOT", root.path())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        while !reached.load(Ordering::Acquire) {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "query writer exited before split"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("query must reach its second real upload object");
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    partial_completion::release_upload(&released).await;
    promote(&b, 2).await;
    let remaining = b.state.manager.tenant_durable_doc_count("docs").unwrap();
    assert!(
        remaining > 0 && remaining < 20_000,
        "must restore a genuinely torn delete: {remaining}"
    );
    let extra = json!({"requests":[
        {"action":"addObject","body":{"objectID":"new-match","count":0}},
        {"action":"addObject","body":{"objectID":"keep","count":1}}]});
    assert_eq!(call(&b, BATCH, None, extra).await.0, StatusCode::OK);
    let answer = call(&b, QUERY, Some("query-cut"), query()).await;
    let count = b.state.manager.tenant_durable_doc_count("docs").unwrap();
    let keep = b
        .state
        .manager
        .get_document("docs", "keep")
        .unwrap()
        .is_some();
    let new_match = b
        .state
        .manager
        .get_document("docs", "new-match")
        .unwrap()
        .is_some();
    let ordinary = call(&b, QUERY, None, query()).await;
    b.state.manager.graceful_shutdown().await;
    assert_eq!(
        answer.0,
        StatusCode::OK,
        "healthy torn query refused for the retry horizon: {:?}",
        answer.1
    );
    assert_eq!(
        ordinary.0,
        StatusCode::OK,
        "main's ordinary no-ID handler stays usable"
    );
    assert!(answer.1["taskID"].as_i64().is_some_and(|n| n > 0));
    assert_eq!(count, 1, "ordinary query must finish all current matches");
    assert!(
        keep && !new_match,
        "fallback has main's selection, without a replay promise"
    );
}
