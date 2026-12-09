//! Exact owner checks across aliases and retained task records.
use super::tasks::*;
use super::AppState;
use crate::test_helpers::TestStateBuilder;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Extension, Router,
};
use flapjack::{TaskInfo, TaskStatus};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/task/:task", get(get_task))
        .route("/1/indexes/:index/task/:task", get(get_task_for_index))
        .with_state(state)
}
async fn read(app: &Router, path: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
async fn settled(state: &AppState, task: &TaskInfo) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if matches!(
                state.manager.get_task(&task.id).unwrap().status,
                TaskStatus::Succeeded | TaskStatus::Failed(_)
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

async fn failed_missing_source_move(state: &Arc<AppState>) -> TaskInfo {
    let app = Router::new()
        .route(
            "/1/indexes/:index/operation",
            axum::routing::post(crate::handlers::indices::operation_index),
        )
        .with_state(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/missing/operation")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"operation":"move", "destination":"a_b", "requireSource":true, "requestId":"task-owner:missing"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let task = state
        .manager
        .get_task(&body["taskID"].as_i64().unwrap().to_string())
        .unwrap();
    settled(state, &task).await;
    task
}

#[tokio::test]
async fn task_owner_failed_move_has_distinct_safe_code_and_keeps_destination() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a_b").unwrap();
    state
        .manager
        .add_documents_durable(
            "a_b",
            vec![
                flapjack::Document::from_json(&json!({"objectID":"kept", "value":"original"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let task = failed_missing_source_move(&state).await;
    let app = router(state.clone());
    for path in [
        format!("/1/task/{}", task.numeric_id),
        format!("/1/indexes/missing/task/{}", task.numeric_id),
    ] {
        let (status, body) = read(&app, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"message":"The move failed.", "status":400, "code":"move_failed"})
        );
    }
    assert!(!root.path().join("missing").exists());
    let kept = state.manager.get_document("a_b", "kept").unwrap().unwrap();
    assert_eq!(kept.to_json()["value"], "original");
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_pending_index_list_uses_exact_names() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a").unwrap();
    state.manager.create_tenant("a_b").unwrap();
    let (release, held) = tokio::sync::oneshot::channel();
    let task = state
        .manager
        .enqueue_index_operation("a_b", async move {
            held.await.unwrap();
            Ok(())
        })
        .unwrap();
    let app = Router::new()
        .route("/1/indexes", get(crate::handlers::indices::list_indices))
        .with_state(state.clone());
    let (status, body) = read(&app, "/1/indexes").await;
    release.send(()).unwrap();
    settled(&state, &task).await;
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    let item = |name: &str| items.iter().find(|item| item["name"] == name).unwrap();
    assert_eq!(item("a")["numberOfPendingTasks"], 0);
    assert_eq!(item("a")["pendingTask"], false);
    assert_eq!(item("a_b")["numberOfPendingTasks"], 1);
    assert_eq!(item("a_b")["pendingTask"], true);
}

async fn operation(
    app: &Router,
    state: &AppState,
    source: &str,
    destination: &str,
    kind: &str,
) -> TaskInfo {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/1/indexes/{source}/operation"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"operation":kind, "destination":destination}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    state
        .manager
        .get_task(&body["taskID"].as_i64().unwrap().to_string())
        .unwrap()
}

#[tokio::test]
async fn task_owner_copy_endpoints_are_recorded_not_inferred_from_prefixes() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant("left").unwrap();
    let app =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    let copied = operation(&app, &state, "left", "right", "copy").await;
    settled(&state, &copied).await;
    for id in [copied.id.clone(), copied.numeric_id.to_string()] {
        for name in ["left", "right"] {
            assert_eq!(
                read(&app, &format!("/1/indexes/{name}/task/{id}")).await.0,
                StatusCode::OK
            );
        }
        for name in ["l", "r", "right_other"] {
            assert_eq!(
                read(&app, &format!("/1/indexes/{name}/task/{id}")).await.0,
                StatusCode::NOT_FOUND
            );
        }
        for name in ["left", "right", "right_other"] {
            let key: crate::auth::ApiKey = serde_json::from_value(json!({
                "hash":"fixture", "salt":"fixture", "createdAt":0,
                "acl":["search"], "indexes":[name],
            }))
            .unwrap();
            let scoped = router(state.clone()).layer(Extension(key));
            assert_eq!(
                read(&scoped, &format!("/1/task/{id}")).await.0,
                if name == "right_other" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                }
            );
        }
    }
    let ordinary = state.manager.make_noop_task("right").unwrap();
    assert_eq!(
        read(
            &app,
            &format!("/1/indexes/left/task/{}", ordinary.numeric_id)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_owner_move_pair_is_exact_while_pending_and_after_startup() {
    use flapjack::index::manager::{MoveTestAction, MoveTestPause, MoveTestStep};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    for name in ["left", "right"] {
        state.manager.create_tenant(name).unwrap();
    }
    let app =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
    let moved = operation(&app, &state, "left", "right", "move").await;
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    let counts = (
        state.manager.pending_task_count("left"),
        state.manager.pending_task_count("right"),
    );
    let pending = read(&app, &format!("/1/indexes/right/task/{}", moved.numeric_id)).await;
    pause.resume();
    settled(&state, &moved).await;
    state.manager.graceful_shutdown().await;
    drop(app);
    drop(state);
    assert_eq!(counts, (1, 1));
    assert_eq!(pending.0, StatusCode::OK);
    assert_eq!(pending.1["status"], "notPublished");
    let next = TestStateBuilder::new(&root).with_analytics().build_shared();
    crate::server::run_pre_serve_barrier(&next).await.unwrap();
    let app = router(next.clone());
    for id in [moved.id, moved.numeric_id.to_string()] {
        for name in ["left", "right"] {
            let (status, body) = read(&app, &format!("/1/indexes/{name}/task/{id}")).await;
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            assert_eq!(body["status"], "published");
        }
        assert_eq!(
            read(&app, &format!("/1/indexes/l/task/{id}")).await.0,
            StatusCode::NOT_FOUND
        );
    }
    next.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_move_receipt_returns_the_same_safe_error_after_startup() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant("a_b").unwrap();
    let task = failed_missing_source_move(&state).await;
    let app =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    let before = read(
        &app,
        "/1/indexes/missing/operation?requestId=task-owner%3Amissing",
    )
    .await;
    state.manager.graceful_shutdown().await;
    drop(app);
    drop(state);
    let next = TestStateBuilder::new(&root).with_analytics().build_shared();
    crate::server::run_pre_serve_barrier(&next).await.unwrap();
    let app =
        crate::test_helpers::build_test_router_for_state(next.clone(), &root, None, root.path());
    let after = read(
        &app,
        "/1/indexes/missing/operation?requestId=task-owner%3Amissing",
    )
    .await;
    let task_read = read(
        &app,
        &format!("/1/indexes/missing/task/{}", task.numeric_id),
    )
    .await;
    next.manager.graceful_shutdown().await;
    assert_eq!(before.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        before.1,
        json!({"message":"The move failed.", "status":400, "code":"move_failed"})
    );
    assert_eq!(after, before);
    assert_eq!(task_read, before);
}

#[tokio::test]
async fn task_owner_memory_aliases_do_not_share_underscore_prefixes() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let app = router(state.clone());
    for (owner, foreign) in [("a_b", "a"), ("a", "a_b")] {
        state.manager.create_tenant(owner).unwrap();
        state.manager.create_tenant(foreign).unwrap();
        let task = state
            .manager
            .enqueue_index_operation(owner, std::future::ready(Ok(())))
            .unwrap();
        settled(&state, &task).await;
        for id in [task.id.clone(), task.numeric_id.to_string()] {
            assert_eq!(
                read(&app, &format!("/1/indexes/{owner}/task/{id}")).await.0,
                StatusCode::OK
            );
            assert_eq!(
                read(&app, &format!("/1/indexes/{foreign}/task/{id}"))
                    .await
                    .0,
                StatusCode::NOT_FOUND,
                "{foreign} does not own {id}"
            );
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_saved_settings_are_exact_after_restart() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let mut tasks = Vec::new();
    for owner in ["a_b", "a"] {
        state.manager.create_tenant(owner).unwrap();
        let task = state
            .manager
            .enqueue_recoverable_settings_operation(owner, json!({}), |_| {
                std::future::ready(Ok(()))
            })
            .unwrap();
        settled(&state, &task).await;
        tasks.push((owner, task));
    }
    state.manager.graceful_shutdown().await;
    drop(state);
    let next = TestStateBuilder::new(&root).build_shared();
    let app = router(next.clone());
    for (owner, task) in &tasks {
        let foreign = if *owner == "a" { "a_b" } else { "a" };
        assert_eq!(
            read(
                &app,
                &format!("/1/indexes/{owner}/task/{}", task.numeric_id)
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            read(
                &app,
                &format!("/1/indexes/{foreign}/task/{}", task.numeric_id)
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    crate::server::run_pre_serve_barrier(&next).await.unwrap();
    for (owner, task) in tasks {
        let foreign = if owner == "a" { "a_b" } else { "a" };
        for id in [task.id, task.numeric_id.to_string()] {
            assert_eq!(
                read(&app, &format!("/1/indexes/{owner}/task/{id}")).await.0,
                StatusCode::OK
            );
            assert_eq!(
                read(&app, &format!("/1/indexes/{foreign}/task/{id}"))
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
        }
    }
    next.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_success_certificates_stay_in_their_index_folder() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let mut tasks = Vec::new();
    for owner in ["a_b", "a"] {
        state.manager.create_tenant(owner).unwrap();
        let task = state
            .manager
            .add_documents_durable(
                owner,
                vec![flapjack::Document::from_json(&json!({"objectID":"kept"})).unwrap()],
            )
            .await
            .unwrap();
        tasks.push((owner, task.numeric_id));
    }
    state.manager.graceful_shutdown().await;
    drop(state);
    let next = TestStateBuilder::new(&root).build_shared();
    let app = router(next.clone());
    for (owner, number) in tasks {
        let foreign = if owner == "a" { "a_b" } else { "a" };
        assert_eq!(
            read(&app, &format!("/1/indexes/{owner}/task/{number}"))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            read(&app, &format!("/1/indexes/{foreign}/task/{number}"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    next.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_global_reads_apply_parent_and_secured_index_restrictions() {
    use crate::auth::{ApiKey, SecuredKeyRestrictions};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a").unwrap();
    state.manager.create_tenant("a_b").unwrap();
    let a = state.manager.make_noop_task("a").unwrap();
    let ab = state.manager.make_noop_task("a_b").unwrap();
    for (allowed, blocked) in [(&a, &ab), (&ab, &a)] {
        let owner = allowed.index_name().unwrap();
        for secured in [false, true] {
            let indexes = if secured { vec![] } else { vec![owner] };
            let key: ApiKey = serde_json::from_value(json!({
                "hash":"fixture", "salt":"fixture", "createdAt":0,
                "acl":["search"], "indexes":indexes,
            }))
            .unwrap();
            let mut app = router(state.clone()).layer(Extension(key));
            if secured {
                app = app.layer(Extension(SecuredKeyRestrictions {
                    restrict_indices: Some(vec![owner.into()]),
                    ..Default::default()
                }));
            }
            for id in [allowed.id.clone(), allowed.numeric_id.to_string()] {
                assert_eq!(read(&app, &format!("/1/task/{id}")).await.0, StatusCode::OK);
            }
            for id in [blocked.id.clone(), blocked.numeric_id.to_string()] {
                assert_eq!(
                    read(&app, &format!("/1/task/{id}")).await.0,
                    StatusCode::NOT_FOUND
                );
            }
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_evicted_plain_failure_stays_unknown_after_thousand_tasks() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a_b").unwrap();
    let failed = state
        .manager
        .enqueue_index_operation(
            "a_b",
            std::future::ready(Err(flapjack::FlapjackError::Io("fixture failure".into()))),
        )
        .unwrap();
    settled(&state, &failed).await;
    for _ in 0..1000 {
        state.manager.make_noop_task("a_b").unwrap();
    }
    let app = router(state.clone());
    for id in [failed.id, failed.numeric_id.to_string()] {
        for path in [format!("/1/task/{id}"), format!("/1/indexes/a_b/task/{id}")] {
            assert_eq!(read(&app, &path).await.0, StatusCode::NOT_FOUND);
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_native_export_keeps_exact_global_authorization() {
    use crate::auth::ApiKey;
    let root = TempDir::new().unwrap();
    let output = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a_b").unwrap();
    let id = state
        .manager
        .export_tenant(&"a_b".into(), output.path().join("copy"))
        .unwrap();
    let task = state.manager.get_task(&id).unwrap();
    settled(&state, &task).await;
    assert_eq!(
        state.manager.get_task(&id).unwrap().status,
        TaskStatus::Succeeded
    );
    // Native exports have always used the global route, not the Algolia task namespace.
    let app = router(state.clone());
    for task_id in [id.clone(), task.numeric_id.to_string()] {
        assert_eq!(
            read(&app, &format!("/1/indexes/a_b/task/{task_id}"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    for (owner, expected) in [("a_b", StatusCode::OK), ("a", StatusCode::NOT_FOUND)] {
        let key: ApiKey = serde_json::from_value(json!({
            "hash":"fixture", "salt":"fixture", "createdAt":0,
            "acl":["search"], "indexes":[owner],
        }))
        .unwrap();
        let app = router(state.clone()).layer(Extension(key));
        for id in [id.clone(), task.numeric_id.to_string()] {
            assert_eq!(read(&app, &format!("/1/task/{id}")).await.0, expected);
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_saved_record_cannot_claim_a_prefix_index() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("a_b").unwrap();
    let task = state
        .manager
        .enqueue_recoverable_settings_operation("a_b", json!({}), |_| std::future::ready(Ok(())))
        .unwrap();
    settled(&state, &task).await;
    state.manager.graceful_shutdown().await;
    drop(state);
    let path = root
        .path()
        .join(".settings_tasks")
        .join(format!("{}.json", task.numeric_id));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["tenant"] = json!("a");
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let next = TestStateBuilder::new(&root).build_shared();
    let app = router(next.clone());
    assert_eq!(
        read(&app, &format!("/1/indexes/a_b/task/{}", task.numeric_id))
            .await
            .0,
        StatusCode::NOT_FOUND,
        "a saved record with a different explicit owner must be refused"
    );
    next.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn task_owner_failed_settings_are_safe_400_with_honest_restart_retention() {
    use axum::routing::put;
    for durable in [false, true] {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).build_shared();
        state.manager.create_tenant("a_b").unwrap();
        let (release, held) = tokio::sync::oneshot::channel();
        let blocker = state
            .manager
            .enqueue_index_operation("a_b", async move {
                held.await.unwrap();
                Ok(())
            })
            .unwrap();
        let app = router(state.clone()).merge(
            Router::new()
                .route(
                    "/1/indexes/:index/settings",
                    put(crate::handlers::settings::set_settings),
                )
                .with_state(state.clone()),
        );
        let body = if durable {
            json!({"replicas":["child"],"hitsPerPage":17})
        } else {
            json!({"hitsPerPage":17})
        };
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/1/indexes/a_b/settings")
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
        let receipt: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "durable={durable}: {receipt}");
        let number = receipt["taskID"].as_i64().unwrap();
        let settings = root.path().join("a_b/settings.json");
        if settings.is_file() {
            std::fs::remove_file(&settings).unwrap();
        }
        std::fs::create_dir(&settings).unwrap();
        state.manager.invalidate_settings_cache("a_b");
        release.send(()).unwrap();
        settled(&state, &blocker).await;
        let task = state.manager.get_task(&number.to_string()).unwrap();
        settled(&state, &task).await;
        assert!(matches!(
            state.manager.get_task(&task.id).unwrap().status,
            TaskStatus::Failed(_)
        ));
        for path in [
            format!("/1/task/{number}"),
            format!("/1/indexes/a_b/task/{number}"),
        ] {
            let (status, body) = read(&app, &path).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body,
                json!({"message":"The task failed.","status":400,"code":"task_failed"})
            );
        }
        state.manager.graceful_shutdown().await;
        drop(app);
        drop(state);
        let next = TestStateBuilder::new(&root).build_shared();
        crate::server::run_pre_serve_barrier(&next).await.unwrap();
        let app = router(next.clone());
        let (status, body) = read(&app, &format!("/1/indexes/a_b/task/{number}")).await;
        if durable {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], "task_failed");
        } else {
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "non-durable failure is unknown after restart, never published"
            );
        }
        next.manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn task_owner_ha_memory_and_restart_certificates_are_index_scoped() {
    use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
    use std::collections::BTreeMap;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let _env = ENV_MUTEX.lock().unwrap();
    let server = MockServer::start().await;
    let objects = Arc::new(std::sync::Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    Mock::given(wiremock::matchers::any()).respond_with(move |request:&wiremock::Request| {
        let query:BTreeMap<_,_>=request.url.query_pairs().into_owned().collect();
        let key=request.url.path().to_owned();let mut objects=objects.lock().unwrap();
        if request.method.as_str()=="GET" && query.contains_key("list-type") {
            let prefix=query.get("prefix").map(String::as_str).unwrap_or("");
            let after=query.get("start-after").map(String::as_str).unwrap_or("");
            let contents:String=objects.iter().filter(|(k,_)|k.trim_start_matches("/task-owner/").starts_with(prefix)&&k.trim_start_matches("/task-owner/")>after)
                .map(|(k,v)|format!("<Contents><Key>{}</Key><Size>{}</Size><LastModified>2026-12-08T00:00:00Z</LastModified></Contents>",k.trim_start_matches("/task-owner/"),v.len())).collect();
            return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>task-owner</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
        }
        match request.method.as_str() {
            "PUT" if objects.contains_key(&key)=>ResponseTemplate::new(412),
            "PUT"=>{objects.insert(key,request.body.clone());ResponseTemplate::new(200)},
            "GET"=>objects.get(&key).map(|b|ResponseTemplate::new(200).set_body_bytes(b.clone())).unwrap_or_else(||ResponseTemplate::new(404)),
            _=>ResponseTemplate::new(405),
        }
    }).mount(&server).await;
    let endpoint = server.uri();
    let _vars = [
        ("FLAPJACK_HA_S3_LOG", "1"),
        ("FLAPJACK_S3_BUCKET", "task-owner"),
        ("FLAPJACK_S3_REGION", "us-east-1"),
        ("FLAPJACK_S3_ENDPOINT", endpoint.as_str()),
        ("AWS_ACCESS_KEY_ID", "local-test"),
        ("AWS_SECRET_ACCESS_KEY", "local-test"),
        (
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"a":"owner-a","a_b":"owner-ab"}"#,
        ),
        ("FLAPJACK_HA_S3_PREFIX", "task-owner"),
    ]
    .into_iter()
    .map(|(n, v)| EnvVarRestoreGuard::set(n, v))
    .collect::<Vec<_>>();
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    for index in ["a", "a_b"] {
        state.manager.create_tenant(index).unwrap();
    }
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.io_timeout = std::time::Duration::from_secs(2);
    config.ack_timeout = std::time::Duration::from_secs(5);
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let log = state.manager.ha_log().unwrap();
    let mut tasks = Vec::new();
    for index in ["a_b", "a"] {
        assert!(log.promote(&state.manager, index, 1).await.unwrap());
        let task = state
            .manager
            .add_documents_durable(
                index,
                vec![flapjack::Document::from_json(&json!({"objectID":"kept"})).unwrap()],
            )
            .await
            .unwrap();
        tasks.push((index, task));
    }
    let app = router(state.clone());
    for (owner, task) in &tasks {
        let foreign = if *owner == "a" { "a_b" } else { "a" };
        for id in [task.id.clone(), task.numeric_id.to_string()] {
            for (allowed, expected) in [(*owner, StatusCode::OK), (foreign, StatusCode::NOT_FOUND)]
            {
                let key: crate::auth::ApiKey = serde_json::from_value(json!({
                    "hash":"fixture", "salt":"fixture", "createdAt":0,
                    "acl":["search"], "indexes":[allowed],
                }))
                .unwrap();
                let scoped = app.clone().layer(Extension(key));
                assert_eq!(read(&scoped, &format!("/1/task/{id}")).await.0, expected);
            }
            assert!(state.manager.ha_client_task(Some(foreign), &id).is_err());
            assert_eq!(
                read(&app, &format!("/1/indexes/{owner}/task/{id}")).await.0,
                StatusCode::OK
            );
            assert_eq!(
                read(&app, &format!("/1/indexes/{foreign}/task/{id}"))
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
        }
    }
    state.manager.graceful_shutdown().await;
    drop(app);
    drop(state);
    let next = TestStateBuilder::new(&root).build_shared();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.io_timeout = std::time::Duration::from_secs(2);
    config.ack_timeout = std::time::Duration::from_secs(5);
    config.prepare_registrations(root.path()).unwrap();
    next.manager.enable_ha_log(config).await.unwrap();
    let log = next.manager.ha_log().unwrap();
    for owner in ["a", "a_b"] {
        assert!(log.promote(&next.manager, owner, 2).await.unwrap());
    }
    let app = router(next.clone());
    for (owner, task) in tasks {
        let foreign = if owner == "a" { "a_b" } else { "a" };
        let (status, body) = read(
            &app,
            &format!("/1/indexes/{owner}/task/{}", task.numeric_id),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "published");
        assert_eq!(
            read(
                &app,
                &format!("/1/indexes/{foreign}/task/{}", task.numeric_id)
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            read(&app, &format!("/1/indexes/{foreign}/task/{}", task.id))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    next.manager.graceful_shutdown().await;
}

/// The vector CI build runs this explicitly after installing the pinned v4/v5 SDKs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "dedicated stock-client CI step installs the pinned npm SDKs and runs this test"]
async fn task_owner_stock_sdk_wait_rejects_failed_without_host_retry() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant("a_b").unwrap();
    let good = state.manager.make_noop_task("a_b").unwrap();
    let bad = state
        .manager
        .enqueue_index_operation(
            "a_b",
            std::future::ready(Err(flapjack::FlapjackError::Io(
                "/fixture/private/data".into(),
            ))),
        )
        .unwrap();
    settled(&state, &bad).await;
    let failed_move = failed_missing_source_move(&state).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (close, closed) = tokio::sync::oneshot::channel();
    let app =
        crate::test_helpers::build_test_router_for_state(state.clone(), &root, None, root.path());
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
            .unwrap()
    });
    // nextest workspace remapping supplies the executing checkout at runtime.
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let engine = manifest.parent().unwrap();
    let script = engine.join("tests/task_owner/client.mjs");
    let sdk = engine.join("tests/large_ha_nightly/sdk/package.json");
    assert!(
        sdk.parent()
            .unwrap()
            .join("node_modules/algoliasearch")
            .is_dir(),
        "run npm ci in the pinned SDK folder first"
    );
    let args = [
        format!("http://{address}"),
        sdk.to_string_lossy().into_owned(),
        good.numeric_id.to_string(),
        bad.numeric_id.to_string(),
        failed_move.numeric_id.to_string(),
    ];
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(script)
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let _ = close.send(());
    server.await.unwrap();
    state.manager.graceful_shutdown().await;
    assert!(
        output.status.success(),
        "stock SDK: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    println!("stock SDK {}", String::from_utf8_lossy(&output.stdout));
}
