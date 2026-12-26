//! Pipeline operations remain distinct even when they name the same record.
use super::*;
use std::{
    future::Future,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};
use wiremock::{Mock, ResponseTemplate};
fn run(test: impl Future<Output = ()>) {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}
struct Fixture {
    n: Node,
    root: tempfile::TempDir,
    server: wiremock::MockServer,
    _env: Vec<EnvVarRestoreGuard>,
}
async fn fixture() -> Fixture {
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let root = tempfile::tempdir().unwrap();
    let mut env = environment(&server.uri());
    env.push(EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"));
    env.push(EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1"));
    let n = node(&root, "retry-admin-a").await;
    promote(&n, 1).await;
    Fixture {
        n,
        root,
        server,
        _env: env,
    }
}
fn usage(n: &Node) -> (u64, u64) {
    n.state.usage_counters.get("docs").map_or((0, 0), |c| {
        (
            c.documents_indexed_total.load(Ordering::Relaxed),
            c.documents_deleted_total.load(Ordering::Relaxed),
        )
    })
}
#[test]
#[serial_test::serial]
fn review_pipeline_receipt_counts_original_operations_once() {
    run(async {
        let f = fixture().await;
        let before = usage(&f.n);
        let body = json!({"requests":[
            {"action":"addObject","body":{"objectID":"x","v":1}},
            {"action":"deleteObject","body":{"objectID":"x"}}]});
        let first = call(&f.n, BATCH, Some("pipeline-count"), body.clone()).await;
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(
            usage(&f.n),
            (before.0 + 1, before.1 + 1),
            "one owner for both operation counts"
        );
        let (a, b) = tokio::join!(
            call(&f.n, BATCH, Some("pipeline-count"), body.clone()),
            call(&f.n, BATCH, Some("pipeline-count"), body)
        );
        assert_eq!(a, first);
        assert_eq!(b, first);
        assert_eq!(usage(&f.n), (before.0 + 1, before.1 + 1));
        let _off = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "0");
        let off = call(
            &f.n,
            BATCH,
            Some("pipeline-count"),
            json!({"requests":[
            {"action":"addObject","body":{"objectID":"x","v":1}},
            {"action":"deleteObject","body":{"objectID":"x"}}]}),
        )
        .await;
        assert_eq!(off.0, StatusCode::OK);
        assert_ne!(off.1["taskID"], first.1["taskID"]);
        assert_eq!(usage(&f.n), (before.0 + 2, before.1 + 2));
        assert!(f
            .n
            .state
            .manager
            .get_document("docs", "x")
            .unwrap()
            .is_none());
        f.n.state.manager.graceful_shutdown().await;
    });
}
#[test]
#[serial_test::serial]
fn review_pipeline_query_counts_deleted_documents_once() {
    run(async {
        let f = fixture().await;
        let seed = json!({"requests":[
            {"action":"addObject","body":{"objectID":"q1","count":0}},
            {"action":"addObject","body":{"objectID":"q2","count":0}}]});
        assert_eq!(call(&f.n, BATCH, None, seed).await.0, StatusCode::OK);
        let before = usage(&f.n);
        let path = "/1/indexes/docs/deleteByQuery";
        let body = json!({"filters":"count = 0"});
        let first = call(&f.n, path, Some("query-count"), body.clone()).await;
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(usage(&f.n), (before.0, before.1 + 2));
        assert_eq!(call(&f.n, path, Some("query-count"), body).await, first);
        assert_eq!(usage(&f.n), (before.0, before.1 + 2));
        f.n.state.manager.graceful_shutdown().await;
    });
}
fn batch(end: &str) -> Value {
    let mut ops = vec![json!({"action":"addObject","body":{"objectID":"x","v":1}})];
    ops.extend((0..1000).map(|i|json!({"action":"addObject","body":{"objectID":format!("pad-{i:04}"),"padding":"x".repeat(16*1024)}})));
    ops.push(if end == "delete" {
        json!({"action":"deleteObject","body":{"objectID":"x"}})
    } else {
        json!({"action":"addObject","body":{"objectID":"x","v":2}})
    });
    if end == "recreate" {
        ops.remove(0);
        ops.pop();
        ops.insert(0, json!({"action":"deleteObject","body":{"objectID":"x"}}));
        ops.insert(0, json!({"action":"partialUpdateObject","body":{"objectID":"x","count":{"_operation":"Increment","value":1}}}));
        ops.extend([7,3].map(|value| json!({"action":"partialUpdateObject","body":{"objectID":"x","count":{"_operation":"Increment","value":value}}})));
    }
    json!({"requests":ops})
}
#[test]
#[serial_test::serial]
fn review_pipeline_torn_repeated_id_keeps_later_save() {
    run(torn("save"));
}
#[test]
#[serial_test::serial]
fn review_pipeline_torn_repeated_id_keeps_later_delete() {
    run(torn("delete"));
}
#[test]
#[serial_test::serial]
fn review_pipeline_torn_delete_then_recreate_covers_only_applied_operations() {
    run(torn("recreate"));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipeline_receipt_child() {
    let Ok(root) = std::env::var("R19_PIPELINE_WRITER_ROOT") else {
        return;
    };
    let aux = tempfile::tempdir().unwrap();
    let n = node_at(std::path::Path::new(&root), &aux, "retry-admin-a").await;
    let _ = raw_call(
        &n,
        BATCH,
        Some("pipeline-cut"),
        batch(&std::env::var("R19_PIPELINE_END").unwrap_or_else(|_| "save".into())),
    )
    .await;
    std::future::pending::<()>().await;
}
async fn torn(end: &str) {
    let Fixture {
        n,
        root,
        server,
        _env,
    } = fixture().await;
    if end == "recreate" {
        assert_eq!(
            call(
                &n,
                BATCH,
                None,
                json!({"requests":[{"action":"addObject","body":{"objectID":"x","count":100}}]})
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    n.state.manager.graceful_shutdown().await;
    drop(n);
    let follower = tempfile::tempdir().unwrap();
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
        "{}::pipeline_receipt_child",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = partial_completion::Writer(
        Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture"])
            .env("R19_PIPELINE_WRITER_ROOT", root.path())
            .env("R19_PIPELINE_END", end)
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        while !reached.load(Ordering::Acquire) {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "writer must reach second upload"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("real upload split must be reached");
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    partial_completion::release_upload(&released).await;
    promote(&b, 2).await;
    check_prefix(&b, end);
    let first = call(&b, BATCH, Some("pipeline-cut"), batch(end)).await;
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(
        call(&b, BATCH, Some("pipeline-cut"), batch(end)).await,
        first
    );
    check_final(&b, end);
    b.state.manager.graceful_shutdown().await;
    drop(b);
    let b = node(&follower, "retry-admin-b").await;
    assert_eq!(
        call(&b, BATCH, Some("pipeline-cut"), batch(end)).await,
        first
    );
    check_final(&b, end);
    b.state.manager.graceful_shutdown().await;
}

fn check_prefix(b: &Node, end: &str) {
    let prefix = b.state.manager.get_document("docs", "x").unwrap();
    if end == "recreate" {
        assert!(
            prefix.is_none(),
            "the delete is canonical before recreation"
        );
    } else {
        assert_eq!(
            prefix.unwrap().to_json()["v"],
            1,
            "first save is already canonical"
        );
    }
}

fn check_final(b: &Node, end: &str) {
    let x = b.state.manager.get_document("docs", "x").unwrap();
    if end == "delete" {
        assert!(x.is_none(), "later delete must not be skipped");
    } else if end == "recreate" {
        assert_eq!(
            x.expect("recreated record must exist").to_json()["count"],
            10
        );
    } else {
        assert_eq!(
            x.unwrap().to_json()["v"],
            2,
            "later save must not be skipped"
        );
    }
}
