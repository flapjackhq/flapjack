use super::{indices::delete_index, search::search, AppState};
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{delete, post},
    Router,
};
use flapjack::{types::Document, TaskStatus};
use serde_json::{json, Value};
use std::{
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:index/query", post(search))
        .route("/1/indexes/:index", delete(delete_index))
        .with_state(state)
}

async fn query(app: &Router) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/products/query")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":"","hitsPerPage":20}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status(), body_json(response).await)
}

async fn seeded(root: &tempfile::TempDir) -> Arc<AppState> {
    let state = TestStateBuilder::new(root).build_shared();
    state.manager.create_tenant("products").unwrap();
    state
        .manager
        .add_documents_sync(
            "products",
            vec![
                Document::from_json(&json!({"objectID":"before","title":"saved record"})).unwrap(),
            ],
        )
        .await
        .unwrap();
    state
}

async fn delete_and_wait(app: Router, state: Arc<AppState>) {
    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/1/indexes/products")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(
        state
            .manager
            .wait_for_pending_tasks(Duration::from_secs(5))
            .await
    );
    assert!(matches!(
        state
            .manager
            .get_task(&body["taskID"].to_string())
            .unwrap()
            .status,
        TaskStatus::Succeeded
    ));
}

fn assert_not_found(response: &(StatusCode, Value)) {
    assert_eq!(response.0, StatusCode::NOT_FOUND, "{}", response.1);
    assert_eq!(
        response.1,
        json!({"message":"Index 'products' does not exist","status":404})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_retirement_four_search_streams_observe_one_switch() {
    let root = tempfile::tempdir().unwrap();
    let state = seeded(&root).await;
    let router = app(Arc::clone(&state));
    let path = root.path().to_path_buf();
    let (reached_tx, reached_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    let _hook = state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name != "products" || phase != "delete-before-remove" {
                return;
            }
            // Model the first unlink, then pause physical removal. On the old path
            // it damages the live index; after retirement it only damages garbage.
            let removing = if path.join("products").exists() {
                path.join("products")
            } else {
                std::fs::read_dir(path.join(".retired_indexes"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path()
            };
            std::fs::remove_file(removing.join("meta.json")).unwrap();
            reached_tx.send(()).unwrap();
            resume_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        }));
    let (advance, phase) = tokio::sync::watch::channel(false);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let mut streams = Vec::new();
    for _ in 0..4 {
        let router = router.clone();
        let mut phase = phase.clone();
        let started = started.clone();
        streams.push(tokio::spawn(async move {
            let mut responses = vec![query(&router).await];
            started.send(()).unwrap();
            phase.changed().await.unwrap();
            for _ in 0..8 {
                responses.push(query(&router).await);
            }
            responses
        }));
    }
    for _ in 0..4 {
        starts.recv().await.unwrap();
    }
    let deleting = tokio::spawn(delete_and_wait(router.clone(), Arc::clone(&state)));
    reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    advance.send(true).unwrap();
    let mut results = Vec::new();
    for stream in streams {
        results.push(stream.await.unwrap());
    }
    resume_tx.send(()).unwrap();
    deleting.await.unwrap();
    for stream in results {
        assert_eq!(stream[0].0, StatusCode::OK);
        assert_eq!(stream[0].1["nbHits"], 1);
        for response in &stream[1..] {
            assert_not_found(response);
        }
    }
    assert_not_found(&query(&router).await);
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_retirement_cold_load_waiting_for_lock_cannot_revive_index() {
    let root = tempfile::tempdir().unwrap();
    let state = seeded(&root).await;
    state.manager.unload_tenant("products");
    let router = app(Arc::clone(&state));
    let (reached_tx, reached_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    let _hook = state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name == "products" && phase == "index-before-load-lock" {
                reached_tx.send(()).unwrap();
                resume_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            }
        }));
    let searching = {
        let router = router.clone();
        tokio::spawn(async move { query(&router).await })
    };
    reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    delete_and_wait(router.clone(), Arc::clone(&state)).await;
    resume_tx.send(()).unwrap();
    let response = searching.await.unwrap();
    assert_not_found(&response);
    assert!(state.manager.loaded_tenant_ids().is_empty());
    assert!(!root.path().join("products").exists());
    state.manager.graceful_shutdown().await;
}

#[test]
#[ignore = "subprocess helper for delete_retirement_restart_sweeps_retired_index"]
fn delete_retirement_crash_child() {
    use std::io::Write;
    let path = std::env::var_os("FLAPJACK_DELETE_RETIREMENT_CHILD_ROOT").unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let manager = flapjack::IndexManager::new(path);
            manager.create_tenant("products").unwrap();
            manager
                .add_documents_sync(
                    "products",
                    vec![
                        Document::from_json(&json!({"objectID":"before","title":"saved record"}))
                            .unwrap(),
                    ],
                )
                .await
                .unwrap();
            let _hook = manager.set_configuration_load_hook_for_test(Arc::new(|name, phase| {
                if name == "products" && phase == "delete-before-remove" {
                    println!("RETIRED_DELETE_READY");
                    std::io::stdout().flush().unwrap();
                    loop {
                        std::thread::park();
                    }
                }
            }));
            manager
                .delete_tenant_for_request(&"products".to_owned())
                .await
                .unwrap();
            // Keep the hook installed until background erasure reaches its
            // crash point; the parent terminates this process at that point.
            std::future::pending::<()>().await;
        });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_retirement_restart_sweeps_retired_index() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let root = tempfile::tempdir().unwrap();
    let mut child = Child(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "handlers::index_delete_retirement_tests::delete_retirement_crash_child",
                "--ignored",
                "--nocapture",
            ])
            .env("FLAPJACK_DELETE_RETIREMENT_CHILD_ROOT", root.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if line.unwrap().contains("RETIRED_DELETE_READY") {
                ready_tx.send(()).unwrap();
                break;
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(15)).unwrap();
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    reader.join().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.repair_publications_before_serve().unwrap();
    let router = app(Arc::clone(&state));
    assert_not_found(&query(&router).await);
    let retired = root.path().join(".retired_indexes");
    assert!(!retired.exists() || std::fs::read_dir(retired).unwrap().next().is_none());
    state.manager.create_tenant("products").unwrap();
    state
        .manager
        .add_documents_sync(
            "products",
            vec![Document::from_json(&json!({"objectID":"after","title":"new record"})).unwrap()],
        )
        .await
        .unwrap();
    let response = query(&router).await;
    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(response.1["nbHits"], 1);
    assert_eq!(response.1["hits"][0]["objectID"], "after");
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_live_search_loop_never_opens_partly_erased_files() {
    let root = tempfile::tempdir().unwrap();
    let state = seeded(&root).await;
    // Files an index owner may keep alongside its components make physical
    // removal observable. No new checkpoint or fault hook is used by this test.
    for n in 0..12000 {
        std::fs::write(
            root.path().join("products").join(format!("metadata-{n}")),
            b"x",
        )
        .unwrap();
    }
    let router = app(Arc::clone(&state));
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let mut searches = Vec::new();
    for _ in 0..4 {
        let app = router.clone();
        let started = started.clone();
        searches.push(tokio::spawn(async move {
            let first = query(&app).await;
            assert_eq!(first.0, StatusCode::OK);
            started.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let result = query(&app).await;
                if result.0 == StatusCode::NOT_FOUND {
                    assert_not_found(&result);
                    break;
                }
                assert_eq!(result.0, StatusCode::OK, "{}", result.1);
                assert!(
                    std::time::Instant::now() < deadline,
                    "delete never became absent"
                );
                tokio::task::yield_now().await;
            }
        }));
    }
    for _ in 0..4 {
        starts.recv().await.unwrap();
    }
    delete_and_wait(router, state.clone()).await;
    for search in searches {
        search.await.unwrap();
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn delete_review_restricted_policy_wait_leaves_async_worker_free() {
    let root = tempfile::tempdir().unwrap();
    let state = seeded(&root).await;
    let router = app(Arc::clone(&state));
    let (entered, entering) = mpsc::channel();
    let (release, releasing) = mpsc::channel();
    let releasing = Mutex::new(releasing);
    let notify = Arc::new(tokio::sync::Notify::new());
    let hook_notify = Arc::clone(&notify);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |index, phase| {
                if index == "products" && phase == "settings-before-policy-read" {
                    entered.send(()).unwrap();
                    hook_notify.notify_one();
                    releasing
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                }
            }));
    let (progress, progressing) = mpsc::channel();
    // Every wait is bounded: code that never reaches the policy checkpoint
    // fails here instead of hanging the suite.
    let heartbeat = tokio::spawn(async move {
        if tokio::time::timeout(Duration::from_secs(10), notify.notified())
            .await
            .is_ok()
        {
            let _ = progress.send(());
        }
    });
    let watchdog = std::thread::spawn(move || {
        let reached = entering.recv_timeout(Duration::from_secs(10)).is_ok();
        let async_progress = reached && progressing.recv_timeout(Duration::from_secs(1)).is_ok();
        let _ = release.send(());
        (reached, async_progress)
    });
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/products/query")
                .header("content-type", "application/json")
                .header("x-flapjack-hide-unretrievable", "true")
                .body(Body::from(r#"{"query":"","hitsPerPage":20}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    heartbeat.await.unwrap();
    let (reached, async_progress) = watchdog.join().unwrap();
    assert!(reached, "the policy read never reached its checkpoint");
    assert!(
        async_progress,
        "policy lock blocked the async worker while the read was held"
    );
    state.manager.graceful_shutdown().await;
}
