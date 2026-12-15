//! A replacement overlays acknowledged post-baseline destination effects.
use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tempfile::TempDir;
use tower::ServiceExt;

pub(crate) async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
async fn put(app: &Router, name: &str, id: &str, body: Value) {
    let (status, reply) = call(app, "PUT", &format!("/1/indexes/{name}/{id}"), body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    wait_task(app, &reply).await;
}

pub(crate) async fn wait_task(app: &Router, reply: &Value) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, result) = call(
                app,
                "GET",
                &format!("/1/task/{}", reply["taskID"]),
                Value::Null,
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
}
async fn start_build(app: &Router) {
    let (status, reply) = call(
        app,
        "POST",
        "/1/configs",
        json!({
            "indexName":"x", "sourceIndices":[{"indexName":"source"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}
async fn finish_build(app: &Router) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, result) = call(app, "GET", "/1/configs/x/status", Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{result}");
            if result["isRunning"] == false {
                assert!(result["lastSuccessfulBuiltAt"].is_string(), "{result}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

fn recorded_searches(root: &std::path::Path) {
    let collector =
        flapjack::analytics::AnalyticsCollector::new(flapjack::analytics::AnalyticsConfig {
            enabled: true,
            data_dir: root.join("analytics"),
            flush_interval_secs: 3600,
            flush_size: 100_000,
            retention_days: 90,
        });
    let now = chrono::Utc::now().timestamp_millis();
    for (query, count) in [("amber", 3), ("zinc", 2)] {
        for ordinal in 0..count {
            collector.record_search(flapjack::analytics::schema::SearchEvent {
                timestamp_ms: now,
                query: query.into(),
                query_id: Some(format!("{query}-{ordinal}")),
                index_name: "source".into(),
                nb_hits: 10,
                processing_time_ms: 1,
                user_token: Some(format!("reader-{ordinal}")),
                user_ip: None,
                filters: None,
                facets: None,
                analytics_tags: None,
                page: 0,
                hits_per_page: 20,
                has_results: true,
                country: None,
                region: None,
                experiment_id: None,
                variant_id: None,
                assignment_method: None,
            });
        }
    }
    collector.flush_searches();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_facts_main_suggestions() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "source-kept", json!({"marker":"source"})).await;
    put(&app, "x", "amber", json!({"query":"old", "popularity":0})).await;
    put(&app, "x", "zinc", json!({"query":"old", "popularity":0})).await;
    recorded_searches(root.path());
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                if tenant == "x" && phase == "overlay-baseline-captured" {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap();
                }
            }));
    start_build(&app).await;
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    put(
        &app,
        "x",
        "amber",
        json!({"query":"customer version", "popularity":100}),
    )
    .await;
    let deleted = state
        .manager
        .delete_documents_durable("x", vec!["zinc".into()])
        .await
        .unwrap();
    assert_eq!(
        state.manager.get_task(&deleted.id).unwrap().status,
        flapjack::types::TaskStatus::Succeeded
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/x/amber", Value::Null).await.1["query"],
        "customer version"
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/x/zinc", Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    // Strictly order the generated write after the acknowledged operations.
    tokio::time::sleep(Duration::from_millis(3)).await;
    release_tx.send(()).unwrap();
    finish_build(&app).await;
    let written = call(&app, "GET", "/1/indexes/x/amber", Value::Null).await;
    let deleted = call(&app, "GET", "/1/indexes/x/zinc", Value::Null).await;
    eprintln!("OVERLAY_FACTS suggestions same_id={written:?} delete={deleted:?}");
    state.manager.graceful_shutdown().await;
    assert_eq!(written.1["query"], "customer version");
    assert_eq!(deleted.0, StatusCode::NOT_FOUND);
}

async fn model_phase(rx: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<String>>>, expected: &str) {
    let phase = tokio::task::spawn_blocking(move || {
        rx.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(phase, expected);
}
struct ModelRelease(std::sync::mpsc::SyncSender<()>);
impl Drop for ModelRelease {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
        let _ = self.0.try_send(());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_model_suggestions() {
    use flapjack::index::manager::replacement_overlay_test_support::{exercise, staged};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "source-kept", json!({"marker":"source"})).await;
    put(&app, "x", "amber", json!({"counter":0})).await;
    recorded_searches(root.path());
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(2);
    let entered_rx = Arc::new(std::sync::Mutex::new(entered_rx));
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(2);
    let release = ModelRelease(release_tx);
    let release_rx = std::sync::Mutex::new(release_rx);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                if tenant == "x"
                    && matches!(phase, "overlay-baseline-captured" | "overlay-staging-ready")
                {
                    entered_tx.send(phase.to_string()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap();
                }
            }));
    start_build(&app).await;
    model_phase(entered_rx.clone(), "overlay-baseline-captured").await;
    let pre = exercise(
        state.manager.clone(),
        "x",
        &["amber", "k2", "k3", "k4"],
        0x5eed20261208,
    )
    .await;
    release.0.send(()).unwrap();
    model_phase(entered_rx, "overlay-staging-ready").await;
    let post = exercise(
        state.manager.clone(),
        "x",
        &["k4", "k5", "k6", "k7"],
        0x5eed20261209,
    )
    .await;
    release.0.send(()).unwrap();
    finish_build(&app).await;
    let base = staged([
        json!({"objectID":"amber","query":"amber","nb_words":1,"popularity":3,"source":{"exact_nb_hits":0}}),
        json!({"objectID":"zinc","query":"zinc","nb_words":1,"popularity":2,"source":{"exact_nb_hits":0}}),
    ]);
    let expected = post.overlay(pre.overlay(base));
    pre.assert_generation(&state.manager, "x", &expected);
    post.assert_generation(&state.manager, "x", &expected);
    pre.assert_tasks(&root.path().join("x"));
    post.assert_tasks(&root.path().join("x"));
    state.manager.graceful_shutdown().await;
    state.manager.unload(&"x".into()).unwrap();
    let restarted = flapjack::IndexManager::new(root.path());
    restarted.repair_publications_before_serve().unwrap();
    pre.assert_generation(&restarted, "x", &expected);
    post.assert_generation(&restarted, "x", &expected);
    pre.assert_tasks(&root.path().join("x"));
    post.assert_tasks(&root.path().join("x"));
    restarted.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_trimmed_suggestions_fails_cleanly_and_keeps_destination_writable() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "source-kept", json!({"marker":"source"})).await;
    put(&app, "x", "kept", json!({"marker":"customer"})).await;
    recorded_searches(root.path());
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                if tenant == "x" && phase == "overlay-baseline-captured" {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap();
                }
            }));
    start_build(&app).await;
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(30)).unwrap())
        .await
        .unwrap();
    put(&app, "x", "during", json!({"marker":"acknowledged"})).await;
    flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
        &state.manager,
        "x",
    );
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = call(&app, "GET", "/1/configs/x/status", Value::Null).await;
            assert_eq!(status.0, StatusCode::OK);
            if status.1["isRunning"] == false {
                assert!(status.1["lastSuccessfulBuiltAt"].is_null());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let log = flapjack::query_suggestions::QsConfigStore::new(root.path()).read_logs("x");
    let reason = log
        .iter()
        .find(|entry| entry.level == "ERROR")
        .unwrap()
        .message
        .clone();
    let stage_left = root.path().join("x__building").exists();
    let namespace = root.path().join(".publication/x");
    assert!(
        !namespace.exists()
            || !std::fs::read_dir(namespace)
                .unwrap()
                .any(|entry| entry.unwrap().path().is_dir()),
        "failed suggestions build left private publication staging"
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/x/kept", Value::Null).await.1["marker"],
        "customer"
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/x/during", Value::Null)
            .await
            .1["marker"],
        "acknowledged"
    );
    put(
        &app,
        "x",
        "after-refusal",
        json!({"marker":"still writable"}),
    )
    .await;
    eprintln!("TRIMMED_SUGGESTIONS reason={reason} stage_left={stage_left}");
    state.manager.graceful_shutdown().await;
    assert!(
        reason.contains("operation-log history") && reason.contains("FLAPJACK_OPLOG_RETENTION") && reason.contains("The destination received more changes during the build than the engine keeps; retry when writes are quieter"),
        "{reason}"
    );
    assert!(
        !stage_left,
        "failed suggestions build stranded its owned staging tree"
    );
}

async fn published(app: &Router, status: StatusCode, reply: Value) -> Value {
    assert_eq!(status, StatusCode::OK, "{reply}");
    let task = reply["taskID"].clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, value) = call(app, "GET", &format!("/1/task/{task}"), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{value}");
            if value["status"] == "published" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    reply
}

async fn build_with_live_mutation<F, Fut, T>(
    mutate: F,
) -> (TempDir, Arc<crate::handlers::AppState>, Router, T)
where
    F: FnOnce(Router, Arc<crate::handlers::AppState>) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "source-kept", json!({"marker":"source"})).await;
    put(&app, "x", "amber", json!({"query":"old","popularity":0})).await;
    put(&app, "x", "zinc", json!({"query":"old","popularity":0})).await;
    recorded_searches(root.path());
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                if tenant == "x" && phase == "overlay-baseline-captured" {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap();
                }
            }));
    start_build(&app).await;
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let result = mutate(app.clone(), state.clone()).await;
    release_tx.send(()).unwrap();
    finish_build(&app).await;
    (root, state, app, result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_facts_clear_main_suggestions() {
    let (_root, state, app, ()) = build_with_live_mutation(|app, _state| async move {
        let (status, reply) = call(&app, "POST", "/1/indexes/x/clear", json!({})).await;
        published(&app, status, reply).await;
    })
    .await;
    let result = call(&app, "POST", "/1/indexes/x/query", json!({"query":""})).await;
    eprintln!("OVERLAY_FACTS clear {result:?}");
    state.manager.graceful_shutdown().await;
    assert_eq!(result.1["nbHits"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_ordered_document_effects_and_tasks_survive_restart() {
    let (root, state, app, tasks) = build_with_live_mutation(|app, _state| async move {
        let operations = [
            (
                "PUT",
                "/1/indexes/x/amber",
                json!({"counter":0,"mark":"first"}),
            ),
            (
                "POST",
                "/1/indexes/x/amber/partial",
                json!({"counter":{"_operation":"Increment","value":1}}),
            ),
            (
                "POST",
                "/1/indexes/x/amber/partial",
                json!({"counter":{"_operation":"Increment","value":2}}),
            ),
            ("DELETE", "/1/indexes/x/zinc", Value::Null),
            (
                "PUT",
                "/1/indexes/x/zinc",
                json!({"mark":"after-delete","popularity":1}),
            ),
            (
                "PUT",
                "/1/indexes/x/saved-then-deleted",
                json!({"mark":"discard"}),
            ),
            ("DELETE", "/1/indexes/x/saved-then-deleted", Value::Null),
            (
                "POST",
                "/1/indexes/x/batch",
                json!({"requests":[
                    {"action":"addObject","body":{"objectID":"batch-record","mark":"one"}},
                    {"action":"addObject","body":{"objectID":"batch-record","mark":"last"}},
                    {"action":"addObject","body":{"objectID":"selected-delete","mark":"selected","popularity":1}}
                ]}),
            ),
            (
                "POST",
                "/1/indexes/x/deleteByQuery",
                json!({"filters":"popularity = 1"}),
            ),
        ];
        let mut tasks = Vec::new();
        for (method, path, body) in operations {
            let (status, reply) = call(&app, method, path, body).await;
            tasks.push(published(&app, status, reply).await["taskID"].clone());
        }
        tasks
    })
    .await;
    async fn check(app: &Router, tasks: &[Value]) {
        assert_eq!(
            call(app, "GET", "/1/indexes/x/amber", Value::Null).await.1["counter"],
            3
        );
        assert_eq!(
            call(app, "GET", "/1/indexes/x/zinc", Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(app, "GET", "/1/indexes/x/batch-record", Value::Null)
                .await
                .1["mark"],
            "last"
        );
        for id in ["saved-then-deleted", "selected-delete"] {
            assert_eq!(
                call(app, "GET", &format!("/1/indexes/x/{id}"), Value::Null)
                    .await
                    .0,
                StatusCode::NOT_FOUND,
                "{id}"
            );
        }
        for task in tasks {
            let (status, body) = call(
                app,
                "GET",
                &format!("/1/indexes/x/task/{task}"),
                Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "published");
        }
    }
    check(&app, &tasks).await;
    state.manager.graceful_shutdown().await;
    drop(app);
    drop(state);
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.repair_publications_before_serve().unwrap();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    check(&app, &tasks).await;
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_journal_boundaries_keep_acknowledged_effects_and_task_history() {
    use flapjack::index::manager::publication::{
        PreStagedPublication, PublicationFaultPoint, PublicationTarget,
    };
    use flapjack::index::version_store::{ClientTaskRead, VersionStore};
    for fault in [
        PublicationFaultPoint::AfterPrepareJournal,
        PublicationFaultPoint::AfterTargetBackup,
        PublicationFaultPoint::AfterStagingPromote,
        PublicationFaultPoint::BeforeCommitJournal,
        PublicationFaultPoint::AfterCommitJournalRename,
    ] {
        let root = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(root.path());
        manager.create_tenant("live").unwrap();
        let doc = |id: &str, title: &str| {
            flapjack::Document::from_json(&json!({"objectID":id,"title":title})).unwrap()
        };
        manager
            .add_documents_durable(
                "live",
                vec![doc("same", "before"), doc("deleted", "before")],
            )
            .await
            .unwrap();
        let baseline = manager
            .capture_replacement_staging_baseline("live")
            .await
            .unwrap();
        let saved = manager
            .add_documents_durable("live", vec![doc("same", "acknowledged")])
            .await
            .unwrap();
        let deleted = manager
            .delete_documents_durable("live", vec!["deleted".into()])
            .await
            .unwrap();
        let publication =
            PreStagedPublication::prepare(root.path(), PublicationTarget::new("live").unwrap())
                .unwrap();
        let work = publication
            .paths()
            .staging
            .parent()
            .unwrap()
            .join(".overlay-build");
        let stage = flapjack::IndexManager::new(&work);
        stage.create_tenant("live").unwrap();
        stage
            .add_documents_durable(
                "live",
                vec![
                    doc("same", "staged"),
                    doc("deleted", "must not resurrect"),
                    doc("stage-only", "new generation"),
                ],
            )
            .await
            .unwrap();
        stage.drain_all_write_queues().await.unwrap();
        stage.unload(&"live".into()).unwrap();
        stage.scrub_transient_runtime_artifacts("live").unwrap();
        drop(stage);
        std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
        std::fs::remove_dir_all(work).unwrap();
        let publishing = manager.clone();
        let crash = tokio::spawn(async move {
            publishing
                .replace_index_contents_from_pre_staged_with_publication_fault_for_test_support(
                    publication,
                    "live",
                    baseline,
                    fault,
                )
                .await
        })
        .await
        .expect_err("checkpoint must interrupt publication");
        assert!(crash.is_panic(), "{fault:?}");
        manager.graceful_shutdown().await;
        drop(manager);
        let manager = flapjack::IndexManager::new(root.path());
        manager.repair_publications_before_serve().unwrap();
        assert_eq!(
            manager
                .get_document("live", "same")
                .unwrap()
                .unwrap()
                .fields["title"],
            flapjack::FieldValue::Text("acknowledged".into()),
            "{fault:?}"
        );
        assert!(
            manager.get_document("live", "deleted").unwrap().is_none(),
            "{fault:?}"
        );
        for task in [saved, deleted] {
            assert!(
                matches!(
                    VersionStore::read_client_task(&root.path().join("live"), task.numeric_id),
                    ClientTaskRead::Published(_)
                ),
                "{fault:?} lost task {}",
                task.id
            );
        }
        manager
            .add_documents_durable("live", vec![doc("same", "later")])
            .await
            .unwrap();
        manager.drain_all_write_queues().await.unwrap();
        manager.unload(&"live".into()).unwrap();
        let bytes =
            flapjack::index::snapshot::export_to_bytes_with_key(&root.path().join("live"), None)
                .unwrap();
        let restored = TempDir::new().unwrap();
        flapjack::index::snapshot::import_from_bytes_with_key(
            &bytes,
            &restored.path().join("live"),
            None,
        )
        .unwrap();
        let copy = flapjack::IndexManager::new(restored.path());
        assert_eq!(
            copy.get_document("live", "same").unwrap().unwrap().fields["title"],
            flapjack::FieldValue::Text("later".into()),
            "{fault:?} archive round trip"
        );
        assert!(
            copy.get_document("live", "deleted").unwrap().is_none(),
            "{fault:?} archive resurrected deletion"
        );
        copy.add_documents_durable("live", vec![doc("same", "after restore")])
            .await
            .unwrap();
        assert_eq!(
            copy.get_document("live", "same").unwrap().unwrap().fields["title"],
            flapjack::FieldValue::Text("after restore".into())
        );
        copy.graceful_shutdown().await;
        manager.graceful_shutdown().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_incarnation_refuses_recreated_moved_in_and_newly_created_targets() {
    use flapjack::index::manager::publication::{
        PreStagedPublication, PublicationFaultPoint, PublicationTarget,
    };
    let mut outcomes = Vec::new();
    for mode in ["recreated", "moved-in", "created-during-build"] {
        let root = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(root.path());
        let doc =
            |id: &str| flapjack::Document::from_json(&json!({"objectID":id,"title":id})).unwrap();
        if mode != "created-during-build" {
            manager.create_tenant("live").unwrap();
            manager
                .add_documents_durable("live", vec![doc("old-1"), doc("old-2")])
                .await
                .unwrap();
        }
        let baseline = manager
            .capture_replacement_staging_baseline("live")
            .await
            .unwrap();
        if mode == "recreated" {
            manager.delete_tenant(&"live".into()).await.unwrap();
        }
        let incoming = if mode == "moved-in" {
            "incoming"
        } else {
            "live"
        };
        manager.create_tenant(incoming).unwrap();
        manager
            .add_documents_durable(incoming, vec![doc("new-1"), doc("new-2"), doc("new-3")])
            .await
            .unwrap();
        if mode == "moved-in" {
            manager.move_index("incoming", "live").await.unwrap();
        }
        let publication =
            PreStagedPublication::prepare(root.path(), PublicationTarget::new("live").unwrap())
                .unwrap();
        let work = publication
            .paths()
            .staging
            .parent()
            .unwrap()
            .join(".domain-build");
        let stage = flapjack::IndexManager::new(&work);
        stage.create_tenant("live").unwrap();
        stage
            .add_documents_durable("live", vec![doc("staged")])
            .await
            .unwrap();
        stage.drain_all_write_queues().await.unwrap();
        stage.unload(&"live".into()).unwrap();
        stage.scrub_transient_runtime_artifacts("live").unwrap();
        drop(stage);
        std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
        std::fs::remove_dir_all(work).unwrap();
        let publishing = manager.clone();
        let result = tokio::spawn(async move {
            publishing
                .replace_index_contents_from_pre_staged_with_publication_fault_for_test_support(
                    publication,
                    "live",
                    baseline,
                    PublicationFaultPoint::BeforeStagingDigest,
                )
                .await
        })
        .await;
        // The injected checkpoint is before the first journal and any live rename.
        for id in ["new-1", "new-2", "new-3"] {
            assert!(
                manager.get_document("live", id).unwrap().is_some(),
                "{mode}: live record changed before activation: {id}"
            );
        }
        assert!(manager.get_document("live", "staged").unwrap().is_none());
        manager.graceful_shutdown().await;
        eprintln!(
            "INCARNATION {mode} cut={} result={result:?}; three acknowledged records intact",
            baseline.value()
        );
        let refused = if mode == "created-during-build" {
            matches!(
                result,
                Ok(Err(flapjack::FlapjackError::ReplacementDestinationCreated))
            )
        } else {
            matches!(
                result,
                Ok(Err(flapjack::FlapjackError::ReplacementDestinationChanged))
            )
        };
        outcomes.push((mode, refused));
    }
    assert!(
        outcomes.iter().all(|(_, refused)| *refused),
        "stale domains reached pre-activation: {outcomes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_empty_existing_cut_requires_unchanged_epoch() {
    use flapjack::index::manager::publication::{
        PreStagedPublication, PublicationFaultPoint, PublicationTarget,
    };
    let mut outcomes = Vec::new();
    for mode in ["unchanged", "clear", "delete-recreate"] {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let manager = state.manager.clone();
        let app = build_test_router_for_state(state.clone(), &root, None, root.path());
        let doc =
            |id: &str| flapjack::Document::from_json(&json!({"objectID":id,"title":id})).unwrap();
        manager.create_tenant("live").unwrap();
        let baseline = manager
            .capture_replacement_staging_baseline("live")
            .await
            .unwrap();
        assert_eq!(baseline.value(), 0);
        if mode == "clear" {
            let (status, reply) = call(&app, "POST", "/1/indexes/live/clear", json!({})).await;
            published(&app, status, reply).await;
        }
        if mode == "delete-recreate" {
            manager.delete_tenant(&"live".into()).await.unwrap();
            manager.create_tenant("live").unwrap();
        }
        manager
            .add_documents_durable("live", vec![doc("acknowledged")])
            .await
            .unwrap();
        let publication =
            PreStagedPublication::prepare(root.path(), PublicationTarget::new("live").unwrap())
                .unwrap();
        let work = publication
            .paths()
            .staging
            .parent()
            .unwrap()
            .join(".empty-build");
        let stage = flapjack::IndexManager::new(&work);
        stage.create_tenant("live").unwrap();
        stage
            .add_documents_durable("live", vec![doc("staged")])
            .await
            .unwrap();
        stage.drain_all_write_queues().await.unwrap();
        stage.unload(&"live".into()).unwrap();
        stage.scrub_transient_runtime_artifacts("live").unwrap();
        drop(stage);
        std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
        std::fs::remove_dir_all(work).unwrap();
        let refused = if mode == "unchanged" {
            manager
                .replace_index_contents_from_pre_staged(publication, "live", baseline)
                .await
                .unwrap();
            assert!(manager.get_document("live", "staged").unwrap().is_some());
            false
        } else {
            let publishing = manager.clone();
            let result = tokio::spawn(async move {
                publishing
                    .replace_index_contents_from_pre_staged_with_publication_fault_for_test_support(
                        publication,
                        "live",
                        baseline,
                        PublicationFaultPoint::BeforeStagingDigest,
                    )
                    .await
            })
            .await;
            assert!(manager.get_document("live", "staged").unwrap().is_none());
            eprintln!("EMPTY_CUT {mode} result={result:?}");
            matches!(
                result,
                Ok(Err(flapjack::FlapjackError::ReplacementBaselineUnavailable))
            )
        };
        assert!(
            manager
                .get_document("live", "acknowledged")
                .unwrap()
                .is_some(),
            "{mode}: acknowledged record changed"
        );
        manager.graceful_shutdown().await;
        outcomes.push((mode, refused));
    }
    assert_eq!(
        outcomes,
        vec![
            ("unchanged", false),
            ("clear", true),
            ("delete-recreate", true)
        ]
    );
}

async fn assert_real_clear_overlay(save_after_clear: bool) {
    let (_root, state, app, ()) = build_with_live_mutation(move |app, _state| async move {
        put(&app, "x", "tail-record", json!({"mark":"before-clear"})).await;
        let (status, reply) = call(&app, "POST", "/1/indexes/x/clear", json!({})).await;
        published(&app, status, reply).await;
        if save_after_clear {
            put(&app, "x", "tail-record", json!({"mark":"after-clear"})).await;
        }
    })
    .await;
    let (status, result) = call(&app, "POST", "/1/indexes/x/query", json!({"query":""})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let expected_count = usize::from(save_after_clear);
    let hits = result["hits"].as_array().unwrap();
    state.manager.graceful_shutdown().await;
    assert_eq!(
        result["nbHits"], expected_count,
        "save_after_clear={save_after_clear}: {result}"
    );
    assert_eq!(hits.len(), expected_count, "{result}");
    if save_after_clear {
        assert_eq!(hits[0]["objectID"], "tail-record");
        assert_eq!(hits[0]["mark"], "after-clear");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_real_clear_discards_earlier_tail_records() {
    assert_real_clear_overlay(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_real_clear_then_save_has_one_record() {
    assert_real_clear_overlay(true).await;
}

async fn assert_clear_effect_and_row_are_one_admission(check_write: bool) {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "x", "before-clear", json!({"mark":"old"})).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let hook = state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name == "x" && phase == "clear-effect-before-row" {
                entered_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
            }
        }));
    let clearing_app = app.clone();
    let clear =
        tokio::spawn(
            async move { call(&clearing_app, "POST", "/1/indexes/x/clear", json!({})).await },
        );
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let write = if check_write {
        Some(
            call(
                &app,
                "PUT",
                "/1/indexes/x/after-clear",
                json!({"mark":"new"}),
            )
            .await,
        )
    } else {
        None
    };
    let target = flapjack::index::manager::publication::PublicationTarget::new("x").unwrap();
    let fence_was_blocked = flapjack::index::manager::publication::publication_admission_is_fenced(
        root.path(),
        &target,
    );
    release_tx.send(()).unwrap();
    let (status, reply) = clear.await.unwrap();
    published(&app, status, reply).await;
    drop(hook);
    if let Some((status, body)) = &write {
        if status.is_success() {
            published(&app, *status, body.clone()).await;
        }
    }
    put(&app, "x", "after-clear", json!({"mark":"new"})).await;
    assert_eq!(
        call(&app, "GET", "/1/indexes/x/after-clear", Value::Null)
            .await
            .1["mark"],
        "new"
    );
    state.manager.graceful_shutdown().await;
    if let Some((status, body)) = write {
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "a write entered between clear effect and log row: {body}"
        );
        assert_eq!(
            body["message"], "Index is temporarily unavailable",
            "{body}"
        );
    } else {
        assert!(
            fence_was_blocked,
            "a replacement fence entered between clear effect and log row"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_clear_excludes_write_until_its_row() {
    assert_clear_effect_and_row_are_one_admission(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_clear_excludes_replacement_until_its_row() {
    assert_clear_effect_and_row_are_one_admission(false).await;
}

fn catch_up_vector_body(mut body: Value, vectors: bool, components: [f32; 3]) -> Value {
    if vectors {
        body["_vectors"] = json!({"default":components});
    }
    body
}

fn assert_catch_up_vectors(manager: &flapjack::IndexManager, clear_after_prefix: bool) {
    manager.get_or_load("live").unwrap();
    let vector_index = manager.get_vector_index("live").unwrap();
    let vector_index = vector_index.read().unwrap();
    assert_eq!(vector_index.len(), if clear_after_prefix { 1 } else { 102 });
    assert_eq!(
        vector_index.get("during-catch-up").unwrap().unwrap(),
        vec![0., 0., 1.]
    );
    if !clear_after_prefix {
        assert_eq!(
            vector_index.get("staged").unwrap().unwrap(),
            vec![1., 0., 0.]
        );
    }
}

type CatchUpPhaseHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

fn catch_up_phase_hook(
    held_phase: &'static str,
    entered: std::sync::mpsc::SyncSender<()>,
    released: std::sync::mpsc::Receiver<()>,
) -> CatchUpPhaseHook {
    use std::sync::atomic::{AtomicBool, Ordering};
    let released = std::sync::Mutex::new(released);
    let once = AtomicBool::new(false);
    Arc::new(move |tenant, phase| {
        if tenant == "live" && phase == held_phase && !once.swap(true, Ordering::SeqCst) {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    })
}

async fn assert_catch_up_readback(
    app: &Router,
    manager: &flapjack::IndexManager,
    clear_after_prefix: bool,
    vectors: bool,
    staged_version: flapjack::index::version_store::VersionRecord,
) {
    // Publication's final drain must include the task admitted in this phase.
    let (status, body) = call(app, "GET", "/1/indexes/live/during-catch-up", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["marker"], "acknowledged");
    assert_eq!(
        manager.tenant_durable_doc_count("live").unwrap(),
        if clear_after_prefix { 1 } else { 102 }
    );
    if vectors {
        assert_catch_up_vectors(manager, clear_after_prefix);
    }
    if !clear_after_prefix {
        assert_eq!(
            manager.get_object_version("live", "staged").unwrap(),
            Some(staged_version),
            "untouched staged proof keeps the opening cut even with a nonempty fenced tail"
        );
    }
}

async fn assert_replacement_catch_up(
    held_phase: &'static str,
    clear_after_prefix: bool,
    vectors: bool,
) {
    use flapjack::index::manager::publication::{PreStagedPublication, PublicationTarget};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    if vectors {
        state.manager.create_tenant("live").unwrap();
        let settings = flapjack::index::settings::IndexSettings {
            embedders: Some(std::collections::HashMap::from([(
                "default".into(),
                json!({"source":"userProvided","dimensions":3}),
            )])),
            ..Default::default()
        };
        settings
            .save(root.path().join("live/settings.json"))
            .unwrap();
        state.manager.invalidate_settings_cache("live");
    }
    put(&app, "live", "old", json!({"marker":"old"})).await;
    let cut = state
        .manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let publication =
        PreStagedPublication::prepare(root.path(), PublicationTarget::new("live").unwrap())
            .unwrap();
    let work = publication
        .paths()
        .staging
        .parent()
        .unwrap()
        .join(".catch-up-build");
    let stage = flapjack::IndexManager::new(&work);
    stage.create_tenant("live").unwrap();
    if vectors {
        state
            .manager
            .get_settings("live")
            .unwrap()
            .save(work.join("live/settings.json"))
            .unwrap();
        stage.invalidate_settings_cache("live");
    }
    let staged_body = catch_up_vector_body(json!({"objectID":"staged"}), vectors, [1., 0., 0.]);
    stage
        .add_documents_durable(
            "live",
            vec![flapjack::Document::from_json(&staged_body).unwrap()],
        )
        .await
        .unwrap();
    stage.drain_all_write_queues().await.unwrap();
    let mut staged_version = stage.get_object_version("live", "staged").unwrap().unwrap();
    staged_version.oplog_seq = cut.value();
    stage.unload(&"live".into()).unwrap();
    stage.scrub_transient_runtime_artifacts("live").unwrap();
    drop(stage);
    std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
    std::fs::remove_dir_all(work).unwrap();
    state
        .manager
        .add_documents_durable(
            "live",
            (0..100)
                .map(|n| {
                    let body = catch_up_vector_body(
                        json!({"objectID":format!("delta-{n}")}),
                        vectors,
                        [0., 1., 0.],
                    );
                    flapjack::Document::from_json(&body).unwrap()
                })
                .collect(),
        )
        .await
        .unwrap();
    let (entered, observed) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let _hook = state
        .manager
        .set_configuration_load_hook_for_test(catch_up_phase_hook(held_phase, entered, released));
    let publishing = state.manager.clone();
    let task = tokio::spawn(async move {
        publishing
            .replace_index_contents_from_pre_staged(publication, "live", cut)
            .await
    });
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    if clear_after_prefix {
        let (status, receipt) = call(&app, "POST", "/1/indexes/live/clear", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        wait_task(&app, &receipt).await;
    }
    let saved_body = catch_up_vector_body(json!({"marker":"acknowledged"}), vectors, [0., 0., 1.]);
    let reply = call(&app, "PUT", "/1/indexes/live/during-catch-up", saved_body).await;
    if reply.0 == StatusCode::OK {
        wait_task(&app, &reply.1).await;
    }
    // Release before assertions so a failing control never strands publication.
    release.send(()).unwrap();
    let publication_result = task.await.unwrap();
    assert_eq!(
        reply.0,
        StatusCode::OK,
        "catch-up must leave write admission open: {:?}",
        reply.1
    );
    publication_result.unwrap();
    assert_catch_up_readback(
        &app,
        &state.manager,
        clear_after_prefix,
        vectors,
        staged_version,
    )
    .await;
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_catch_up_does_not_refuse_live_writes() {
    assert_replacement_catch_up("overlay-replay-window", false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_final_tail_includes_the_acknowledged_write_after_preparation() {
    assert_replacement_catch_up("overlay-prefix-prepared", false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_late_clear_reprepares_with_writes_open() {
    assert_replacement_catch_up("overlay-prefix-prepared", true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_final_tail_preserves_staged_and_new_vectors() {
    assert_replacement_catch_up("overlay-prefix-prepared", false, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_late_clear_reprepares_vectors() {
    assert_replacement_catch_up("overlay-prefix-prepared", true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_suggestions_catch_up_does_not_refuse_live_writes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "seed", json!({"title":"seed"})).await;
    put(&app, "x", "old", json!({"query":"old","popularity":0})).await;
    recorded_searches(root.path());
    let (entered, observed) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = std::sync::Mutex::new(released);
    let once = AtomicBool::new(false);
    let _hook =
        state
            .manager
            .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                if tenant == "x"
                    && phase == "overlay-replay-window"
                    && !once.swap(true, Ordering::SeqCst)
                {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                }
            }));
    start_build(&app).await;
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let saved = call(
        &app,
        "PUT",
        "/1/indexes/x/during-catch-up",
        json!({"query":"acknowledged","popularity":12}),
    )
    .await;
    release.send(()).unwrap();
    finish_build(&app).await;
    assert_eq!(
        saved.0,
        StatusCode::OK,
        "suggestions replay refused a valid write: {:?}",
        saved.1
    );
    let (status, body) = call(&app, "GET", "/1/indexes/x/during-catch-up", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"], "acknowledged");
    assert_eq!(state.manager.tenant_durable_doc_count("x").unwrap(), 3);
    state.manager.graceful_shutdown().await;
}

async fn prepare_review_fixture(
    manager: &flapjack::IndexManager,
    bodies: Vec<Value>,
) -> flapjack::index::manager::publication::PreStagedPublication {
    use flapjack::index::manager::publication::{PreStagedPublication, PublicationTarget};
    let publication =
        PreStagedPublication::prepare(&manager.base_path, PublicationTarget::new("live").unwrap())
            .unwrap();
    let work = publication
        .paths()
        .staging
        .parent()
        .unwrap()
        .join(".review-build");
    let stage = flapjack::IndexManager::new(&work);
    stage.create_tenant("live").unwrap();
    stage
        .add_documents_durable(
            "live",
            bodies
                .iter()
                .map(|body| flapjack::Document::from_json(body).unwrap())
                .collect(),
        )
        .await
        .unwrap();
    stage.drain_all_write_queues().await.unwrap();
    stage.unload(&"live".into()).unwrap();
    stage.scrub_transient_runtime_artifacts("live").unwrap();
    drop(stage);
    std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
    std::fs::remove_dir_all(work).unwrap();
    publication
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_replays_resolved_patch_and_selected_delete_effects() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(
        &app,
        "live",
        "patched",
        json!({"title":"old body","views":1}),
    )
    .await;
    put(&app, "live", "selected", json!({"popularity":1})).await;
    let cut = state
        .manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let publication = prepare_review_fixture(
        &state.manager,
        vec![
            json!({"objectID":"patched","title":"imported body","importedOnly":true,"views":100}),
            json!({"objectID":"selected","popularity":0}),
            json!({"objectID":"staged-only","popularity":1}),
        ],
    )
    .await;
    let (status, reply) = call(
        &app,
        "POST",
        "/1/indexes/live/patched/partial",
        json!({"views":{"_operation":"Increment","value":2}}),
    )
    .await;
    published(&app, status, reply).await;
    let (status, reply) = call(
        &app,
        "POST",
        "/1/indexes/live/deleteByQuery",
        json!({"filters":"popularity = 1"}),
    )
    .await;
    published(&app, status, reply).await;
    state
        .manager
        .replace_index_contents_from_pre_staged(publication, "live", cut)
        .await
        .unwrap();
    let (status, body) = call(&app, "GET", "/1/indexes/live/patched", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "old body");
    assert_eq!(body["views"], 3);
    assert!(
        body.get("importedOnly").is_none(),
        "patch replays the whole resolved destination body: {body}"
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/live/selected", Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "GET", "/1/indexes/live/staged-only", Value::Null)
            .await
            .0,
        StatusCode::OK,
        "deleteByQuery replays only the IDs it actually selected"
    );
    assert_eq!(state.manager.tenant_durable_doc_count("live").unwrap(), 2);
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_mixed_batch_idempotent_retry_keeps_original_receipt() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "live", "deleted", json!({"marker":"old"})).await;
    let cut = state
        .manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let publication = prepare_review_fixture(
        &state.manager,
        vec![
            json!({"objectID":"deleted","marker":"imported"}),
            json!({"objectID":"untouched","marker":"imported"}),
        ],
    )
    .await;
    let body = json!({"requests":[
        {"action":"addObject","body":{"objectID":"same","counter":0}},
        {"action":"partialUpdateObject","body":{"objectID":"same","counter":{"_operation":"Increment","value":2}}},
        {"action":"deleteObject","body":{"objectID":"deleted"}},
        {"action":"addObject","body":{"objectID":"gone","marker":"temporary"}},
        {"action":"deleteObject","body":{"objectID":"gone"}}
    ]});
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/live/batch")
                .header("content-type", "application/json")
                .header("x-flapjack-idempotency-key", "overlay-mixed-retry")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get("x-flapjack-idempotency-replayed")
        .is_none());
    let original = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let receipt: Value = serde_json::from_slice(&original).unwrap();
    wait_task(&app, &receipt).await;
    // Move the single-use publication handle only after the first admission.
    state
        .manager
        .replace_index_contents_from_pre_staged(publication, "live", cut)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/live/batch")
                .header("content-type", "application/json")
                .header("x-flapjack-idempotency-key", "overlay-mixed-retry")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-flapjack-idempotency-replayed"],
        "true"
    );
    let replay = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(original, replay);
    let receipt: Value = serde_json::from_slice(&replay).unwrap();
    wait_task(&app, &receipt).await;
    assert_eq!(
        call(&app, "GET", "/1/indexes/live/same", Value::Null)
            .await
            .1["counter"],
        2
    );
    for id in ["deleted", "gone"] {
        assert_eq!(
            call(&app, "GET", &format!("/1/indexes/live/{id}"), Value::Null)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(state.manager.tenant_durable_doc_count("live").unwrap(), 2);
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_cut_row_retention_is_inclusive() {
    for retain_cut in [true, false] {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let app = build_test_router_for_state(state.clone(), &root, None, root.path());
        put(&app, "live", "before", json!({"value":0})).await;
        let log = state.manager.get_oplog("live").unwrap();
        flapjack::index::manager::replacement_overlay_test_support::rotate_current_tail(
            &state.manager,
            "live",
        );
        put(&app, "live", "at-cut", json!({"value":1})).await;
        let cut = state
            .manager
            .capture_replacement_staging_baseline("live")
            .await
            .unwrap();
        flapjack::index::manager::replacement_overlay_test_support::rotate_current_tail(
            &state.manager,
            "live",
        );
        put(&app, "live", "after-cut", json!({"value":2})).await;
        flapjack::index::manager::replacement_overlay_test_support::rotate_current_tail(
            &state.manager,
            "live",
        );
        log.truncate_before(cut.value() + u64::from(!retain_cut))
            .unwrap();
        let publication =
            prepare_review_fixture(&state.manager, vec![json!({"objectID":"staged"})]).await;
        let result = state
            .manager
            .replace_index_contents_from_pre_staged(publication, "live", cut)
            .await;
        if retain_cut {
            result.unwrap();
            assert!(state
                .manager
                .get_document("live", "staged")
                .unwrap()
                .is_some());
            assert!(state
                .manager
                .get_document("live", "after-cut")
                .unwrap()
                .is_some());
            assert!(state
                .manager
                .get_document("live", "at-cut")
                .unwrap()
                .is_none());
        } else {
            assert!(
                matches!(
                    result,
                    Err(flapjack::FlapjackError::ReplacementHistoryUnavailable)
                ),
                "{result:?}"
            );
            assert!(state
                .manager
                .get_document("live", "at-cut")
                .unwrap()
                .is_some());
            assert!(state
                .manager
                .get_document("live", "after-cut")
                .unwrap()
                .is_some());
            assert!(state
                .manager
                .get_document("live", "staged")
                .unwrap()
                .is_none());
        }
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_same_prefix_move_away_and_back_is_currently_accepted() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "live", "before", json!({"value":0})).await;
    let cut = state
        .manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let publication =
        prepare_review_fixture(&state.manager, vec![json!({"objectID":"staged"})]).await;
    state.manager.move_index("live", "away").await.unwrap();
    state.manager.move_index("away", "live").await.unwrap();
    put(&app, "live", "after-return", json!({"value":1})).await;
    state
        .manager
        .replace_index_contents_from_pre_staged(publication, "live", cut)
        .await
        .unwrap();
    assert!(state
        .manager
        .get_document("live", "staged")
        .unwrap()
        .is_some());
    assert!(state
        .manager
        .get_document("live", "after-return")
        .unwrap()
        .is_some());
    assert!(state
        .manager
        .get_document("live", "before")
        .unwrap()
        .is_none());
    assert_eq!(state.manager.tenant_durable_doc_count("live").unwrap(), 2);
    state.manager.graceful_shutdown().await;
}

type HttpWriteAcknowledgement = (String, Value, Value);

async fn drive_catch_up_passes(
    controller_app: Router,
    acks: Arc<std::sync::Mutex<Vec<HttpWriteAcknowledgement>>>,
    converges: bool,
    receive: std::sync::mpsc::Receiver<usize>,
    release: std::sync::mpsc::Sender<()>,
) {
    let receive = Arc::new(std::sync::Mutex::new(receive));
    loop {
        let receiver = receive.clone();
        let next = tokio::task::spawn_blocking(move || {
            receiver
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
        })
        .await
        .unwrap();
        let pass = match next {
            Ok(pass) => pass,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(error) => panic!("prefix checkpoint: {error}"),
        };
        if pass <= if converges { 2 } else { 4 } {
            let bodies=(0..64).map(|n|json!({"objectID":format!("round-{pass}-{n}"),"mark":format!("round-{pass}"),"payload":"x".repeat(64*1024)})).collect::<Vec<_>>();
            let (status,reply)=call(&controller_app,"POST","/1/indexes/live/batch",json!({"requests":bodies.iter().map(|body|json!({"action":"addObject","body":body})).collect::<Vec<_>>()})).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            wait_task(&controller_app, &reply).await;
            acks.lock().unwrap().extend(bodies.into_iter().map(|body| {
                (
                    body["objectID"].as_str().unwrap().to_owned(),
                    body,
                    reply.clone(),
                )
            }));
        }
        release.send(()).unwrap();
    }
}

async fn assert_catch_up_pass_outcome(
    app: &Router,
    result: flapjack::Result<flapjack::types::TaskInfo>,
    converges: bool,
    paths: &flapjack::index::manager::publication::PublicationPaths,
    counts: (usize, usize, usize, usize),
) {
    let (starts, passes, fences, refused) = counts;
    if converges {
        assert!(result.is_ok(), "{result:?}");
        assert!(passes <= 3);
        assert_eq!(starts, 1, "a pass must continue, not rebuild from the cut");
        assert_eq!(fences, 1);
        assert_eq!(
            call(app, "GET", "/1/indexes/live/staged", Value::Null)
                .await
                .0,
            StatusCode::OK
        );
    } else {
        let error =
            result.expect_err("nonconverging writes must end in a bounded retryable refusal");
        assert_eq!(
            error.replacement_refusal_code(),
            Some("replacement_catch_up_busy")
        );
        assert_eq!(passes, 3);
        assert_eq!(fences, 0);
        assert_eq!(refused, 0);
        assert!(!paths.staging.exists());
        assert!(!paths.journal.exists());
        assert_eq!(
            call(app, "GET", "/1/indexes/live/old", Value::Null).await.0,
            StatusCode::OK
        );
    }
}

async fn assert_replacement_catch_up_passes(empty: bool, converges: bool) {
    use flapjack::index::manager::publication::{PreStagedPublication, PublicationTarget};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    };
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    state.manager.create_tenant("live").unwrap();
    if !empty {
        put(&app, "live", "old", json!({"mark":"old"})).await;
    }
    let cut = state
        .manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let publication =
        PreStagedPublication::prepare(root.path(), PublicationTarget::new("live").unwrap())
            .unwrap();
    let paths = publication.paths().clone();
    let work = paths.staging.parent().unwrap().join(".pass-stage");
    let stage = flapjack::index::manager::IndexManager::new(&work);
    stage.create_tenant("live").unwrap();
    stage
        .add_documents_durable(
            "live",
            vec![
                flapjack::Document::from_json(&json!({"objectID":"staged","mark":"staged"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    stage.drain_all_write_queues().await.unwrap();
    stage.unload(&"live".into()).unwrap();
    stage.scrub_transient_runtime_artifacts("live").unwrap();
    drop(stage);
    std::fs::rename(work.join("live"), &paths.staging).unwrap();
    std::fs::remove_dir_all(work).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let passes = Arc::new(AtomicUsize::new(0));
    let fences = Arc::new(AtomicUsize::new(0));
    let (entered, receive) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let (hstarts, hpasses, hfences) = (starts.clone(), passes.clone(), fences.clone());
    let hook = state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name != "live" {
                return;
            }
            if phase == "overlay-replay-window" {
                hstarts.fetch_add(1, Ordering::SeqCst);
            }
            if phase == "overlay-fence-drained" {
                hfences.fetch_add(1, Ordering::SeqCst);
            }
            if phase == "overlay-prefix-prepared" {
                let pass = hpasses.fetch_add(1, Ordering::SeqCst) + 1;
                entered.send(pass).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
            }
        }));
    let acknowledged = Arc::new(Mutex::new(Vec::<(String, Value, Value)>::new()));
    let controller = tokio::spawn(drive_catch_up_passes(
        app.clone(),
        acknowledged.clone(),
        converges,
        receive,
        release,
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let refused = Arc::new(AtomicUsize::new(0));
    let (actor_app, actor_acks, actor_stop, actor_refused) = (
        app.clone(),
        acknowledged.clone(),
        stop.clone(),
        refused.clone(),
    );
    let actor = tokio::spawn(async move {
        let mut n = 0;
        while !actor_stop.load(Ordering::SeqCst) {
            let id = format!("actor-{n}");
            let body = json!({"mark":"acknowledged"});
            let (status, reply) = call(
                &actor_app,
                "PUT",
                &format!("/1/indexes/live/{id}"),
                body.clone(),
            )
            .await;
            match status {
                StatusCode::OK => {
                    wait_task(&actor_app, &reply).await;
                    actor_acks.lock().unwrap().push((id, body, reply));
                    n += 1;
                }
                StatusCode::SERVICE_UNAVAILABLE => {
                    actor_refused.fetch_add(1, Ordering::SeqCst);
                }
                _ => panic!("unexpected write status {status}: {reply}"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        state
            .manager
            .replace_index_contents_from_pre_staged(publication, "live", cut),
    )
    .await;
    eprintln!("PASS_PUBLICATION_RESULT empty={empty} converges={converges}: {result:?}");
    stop.store(true, Ordering::SeqCst);
    drop(hook);
    controller.await.unwrap();
    actor.await.unwrap();
    let result = result.unwrap();
    let acks = acknowledged.lock().unwrap().clone();
    eprintln!("CATCH_UP_PASSES empty={empty} converges={converges} starts={} passes={} fences={} refused={} acknowledged={}",starts.load(Ordering::SeqCst),passes.load(Ordering::SeqCst),fences.load(Ordering::SeqCst),refused.load(Ordering::SeqCst),acks.len());
    assert_catch_up_pass_outcome(
        &app,
        result,
        converges,
        &paths,
        (
            starts.load(Ordering::SeqCst),
            passes.load(Ordering::SeqCst),
            fences.load(Ordering::SeqCst),
            refused.load(Ordering::SeqCst),
        ),
    )
    .await;
    for (id, body, task) in &acks {
        wait_task(&app, task).await;
        let (status, actual) =
            call(&app, "GET", &format!("/1/indexes/live/{id}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "acknowledged record {id} vanished");
        let mut expected = body.clone();
        expected
            .as_object_mut()
            .unwrap()
            .insert("objectID".into(), json!(id));
        assert_eq!(actual, expected, "acknowledged body {id} changed");
    }
    assert_eq!(
        state.manager.tenant_durable_doc_count("live").unwrap(),
        acks.len() as u64 + 1
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_review_passes_converge_without_restarting_the_prefix() {
    assert_replacement_catch_up_passes(false, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_review_passes_empty_cut_survives_large_tails() {
    assert_replacement_catch_up_passes(true, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_review_passes_nonconverging_writes_refuse_at_cap() {
    assert_replacement_catch_up_passes(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_clear_row_exists_when_admission_reopens() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "x", "old", json!({"mark":"old"})).await;
    let log = state.manager.get_existing_oplog("x").unwrap().unwrap();
    let before = log.current_seq();
    let (entered, receive) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = std::sync::Mutex::new(released);
    let hook = state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name == "x" && phase == "clear-admission-released" {
                entered.send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }));
    let clearing_app = app.clone();
    let clearing =
        tokio::spawn(
            async move { call(&clearing_app, "POST", "/1/indexes/x/clear", json!({})).await },
        );
    tokio::task::spawn_blocking(move || receive.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let rows = log.read_since(before).unwrap();
    let target = flapjack::index::manager::publication::PublicationTarget::new("x").unwrap();
    let still_fenced = flapjack::index::manager::publication::publication_admission_is_fenced(
        root.path(),
        &target,
    );
    release.send(()).unwrap();
    let (status, reply) = clearing.await.unwrap();
    drop(hook);
    published(&app, status, reply).await;
    assert!(
        !still_fenced,
        "the probe must be AFTER the clear fence releases"
    );
    assert_eq!(
        rows.iter()
            .filter(|entry| entry.op_type == "clear_index")
            .count(),
        1,
        "moving the append back to the handler leaves this reopened interval without its clear row"
    );
    state.manager.graceful_shutdown().await;
}

async fn wait_index_task(app: &Router, target: &str, reply: &Value) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, result) = call(
                app,
                "GET",
                &format!("/1/indexes/{target}/task/{}", reply["taskID"]),
                Value::Null,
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
}

/// Continuous HTTP writers stay live across capture, each prefix and the final
/// fence. Only successful HTTP admissions enter the independent serial model.
async fn assert_model_http_generation(
    app: &Router,
    target: &str,
    expected: &std::collections::BTreeMap<String, Value>,
    ids: &std::collections::BTreeSet<String>,
    acknowledged: &[ModelAcknowledgement],
) {
    for id in ids {
        let (status, body) = call(
            app,
            "GET",
            &format!("/1/indexes/{target}/{id}"),
            Value::Null,
        )
        .await;
        match expected.get(id) {
            Some(wanted) => {
                assert_eq!(status, StatusCode::OK, "{id}: {body}");
                assert_eq!(
                    &body,
                    wanted,
                    "{id}; {} acknowledged effects",
                    acknowledged.len()
                );
            }
            None => assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}"),
        }
    }
}

async fn assert_http_model_next_generation(
    app: &Router,
    target: &str,
    expected: &mut std::collections::BTreeMap<String, Value>,
    ids: &mut std::collections::BTreeSet<String>,
    acknowledged: &[ModelAcknowledgement],
    manager: &flapjack::IndexManager,
    next_generation: Option<Vec<Value>>,
) {
    if let Some(next_generation) = next_generation {
        *expected = next_generation
            .into_iter()
            .map(|body| (body["objectID"].as_str().unwrap().into(), body))
            .collect();
        ids.extend(expected.keys().cloned());
        assert_model_http_generation(app, target, expected, ids, acknowledged).await;
        assert_eq!(
            manager.tenant_durable_doc_count(target).unwrap(),
            expected.len() as u64
        );
    }
}

type ModelAcknowledgement = (u64, String, Option<Value>);

fn run_http_model_checkpoint(action: impl FnOnce()) {
    // Async publication checkpoints must release their runtime worker. Native
    // write workers already own a separate current-thread runtime/OS thread.
    if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
        matches!(
            handle.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        )
    }) {
        tokio::task::block_in_place(action);
    } else {
        action();
    }
}

struct HttpDrainProbe {
    pause: Arc<std::sync::atomic::AtomicBool>,
    active: Arc<std::sync::atomic::AtomicBool>,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    refused: Arc<std::sync::atomic::AtomicUsize>,
    writer_state: Arc<std::sync::Mutex<String>>,
    armed: std::sync::atomic::AtomicBool,
    held: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: std::sync::mpsc::Sender<()>,
    writes: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}
impl HttpDrainProbe {
    async fn admit_held(
        self: &Arc<Self>,
        app: Router,
        target: String,
        phase: &str,
        acks: Arc<std::sync::Mutex<Vec<ModelAcknowledgement>>>,
    ) {
        use std::sync::atomic::Ordering;
        self.pause.store(true, Ordering::SeqCst);
        let before = (
            self.attempts.load(Ordering::SeqCst),
            self.refused.load(Ordering::SeqCst),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.active.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "model pause at {phase}: {error}; attempts/refused {before:?} -> {:?}; active={}; writer={}",
                (
                    self.attempts.load(Ordering::SeqCst),
                    self.refused.load(Ordering::SeqCst)
                ),
                self.active.load(Ordering::SeqCst),
                self.writer_state.lock().unwrap().as_str()
            )
        });
        assert!(!self.held.load(Ordering::SeqCst));
        self.armed.store(true, Ordering::SeqCst);
        let id = format!("in-flight-{phase}");
        let body = json!({"objectID":id,"phase":phase});
        self.writes.lock().unwrap().push(tokio::spawn(async move {
            let (status, reply) = call(
                &app,
                "POST",
                &format!("/1/indexes/{target}/batch"),
                json!({"requests":[{"action":"addObject","body":body}]}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            wait_index_task(&app, &target, &reply).await;
            acks.lock()
                .unwrap()
                .push((reply["taskID"].as_u64().unwrap(), id, Some(body)));
        }));
        tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
            .await
            .unwrap();
        assert!(
            self.held.load(Ordering::SeqCst),
            "an admitted HTTP write must be held before commit"
        );
        self.pause.store(false, Ordering::SeqCst);
    }
    fn drain(&self) {
        assert!(
            self.held.load(std::sync::atomic::Ordering::SeqCst),
            "the replacement must reach its drain with an admitted write still in flight"
        );
        self.release.send(()).unwrap();
    }
}

fn assert_http_model_phases(busy: bool, phases: &[String], refused: usize) {
    let required = if busy {
        vec![
            "overlay-baseline-draining",
            "overlay-baseline-inflight",
            "overlay-baseline-drained",
            "overlay-prefix-prepared",
        ]
    } else {
        vec![
            "overlay-baseline-draining",
            "overlay-baseline-inflight",
            "overlay-baseline-drained",
            "overlay-prefix-prepared",
            "overlay-fence-draining",
            "overlay-fence-inflight",
            "overlay-fence-drained",
        ]
    };
    for phase in required {
        assert!(
            phases.iter().any(|seen| seen == phase),
            "missing {phase}: {phases:?}"
        );
    }
    assert_eq!(
        phases
            .iter()
            .filter(|phase| phase.as_str() == "overlay-prefix-prepared")
            .count(),
        if busy { 3 } else { 2 },
        "the >4 MiB HTTP tail must continue without restarting: {phases:?}"
    );
    assert!(
        refused >= if busy { 1 } else { 2 },
        "each admission fence must refuse an HTTP attempt"
    );
    if busy {
        assert!(
            !phases
                .iter()
                .any(|phase| phase.starts_with("overlay-fence-")),
            "refuse before taking the final fence: {phases:?}"
        );
    }
}

pub(crate) struct ContinuousOverlayModel {
    busy: bool,
    pause: Arc<std::sync::atomic::AtomicBool>,
    active: Arc<std::sync::atomic::AtomicBool>,
    controllers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    refused: Arc<std::sync::atomic::AtomicUsize>,
    writer_state: Arc<std::sync::Mutex<String>>,
    cut: Arc<std::sync::atomic::AtomicU64>,
    phases: Arc<std::sync::Mutex<Vec<String>>>,
    acknowledgements: Arc<std::sync::Mutex<Vec<ModelAcknowledgement>>>,
    writer: tokio::task::JoinHandle<()>,
    app: Router,
    target: String,
}
impl ContinuousOverlayModel {
    pub(crate) async fn start(app: Router, target: &str, ids: &[&str]) -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        let pause = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let (actor_pause, actor_active) = (pause.clone(), active.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let refused = Arc::new(AtomicUsize::new(0));
        let writer_state = Arc::new(std::sync::Mutex::new("starting".to_string()));
        let actor_state = writer_state.clone();
        let acknowledgements = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (done, tried, refusals, accepted, router, name) = (
            stop.clone(),
            attempts.clone(),
            refused.clone(),
            acknowledgements.clone(),
            app.clone(),
            target.to_owned(),
        );
        let ids = ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        assert_eq!(ids.len(), 4);
        let writer = tokio::spawn(async move {
            let mut random = 0x5eed20261209u64;
            let mut n = 0;
            while !done.load(Ordering::SeqCst) {
                actor_active.store(true, Ordering::SeqCst);
                if actor_pause.load(Ordering::SeqCst) {
                    actor_active.store(false, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    continue;
                }
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let id = ids[((random >> 20) % 4) as usize].clone();
                let deleted = random.is_multiple_of(3);
                let body = json!({"objectID":id,"modelSequence":n,"seed":0x5eed20261209u64});
                loop {
                    *actor_state.lock().unwrap() =
                        format!("request n={n} id={id} deleted={deleted}");
                    let (status, reply) = call(
                        &router,
                        "POST",
                        &format!("/1/indexes/{name}/batch"),
                        json!({"requests":[{"action":if deleted{"deleteObject"}else{"addObject"},"body":if deleted{json!({"objectID":id})}else{body.clone()}}]}),
                    )
                    .await;
                    match status {
                        StatusCode::OK => {
                            *actor_state.lock().unwrap() =
                                format!("waiting for task {}", reply["taskID"]);
                            wait_index_task(&router, &name, &reply).await;
                            accepted.lock().unwrap().push((
                                reply["taskID"].as_u64().unwrap(),
                                id.clone(),
                                (!deleted).then_some(body.clone()),
                            ));
                            n += 1;
                            tried.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                        StatusCode::SERVICE_UNAVAILABLE => {
                            *actor_state.lock().unwrap() = "unaccepted 503".into();
                            refusals.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {
                            panic!("seed=0x5eed20261209 attempt={n} status={status} reply={reply}")
                        }
                    }
                    tried.fetch_add(1, Ordering::SeqCst);
                    if actor_pause.load(Ordering::SeqCst) || done.load(Ordering::SeqCst) {
                        // No task was admitted. Yield without choosing another
                        // operation, then resume this exact request after the probe.
                        actor_active.store(false, Ordering::SeqCst);
                        *actor_state.lock().unwrap() = "paused unaccepted retry".into();
                        while actor_pause.load(Ordering::SeqCst) && !done.load(Ordering::SeqCst) {
                            tokio::task::yield_now().await;
                        }
                        if done.load(Ordering::SeqCst) {
                            return;
                        }
                        actor_active.store(true, Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                actor_active.store(false, Ordering::SeqCst);
                *actor_state.lock().unwrap() = "idle".into();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while acknowledgements.lock().unwrap().len() < 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        Self {
            busy: false,
            pause,
            active,
            controllers: std::sync::Mutex::new(Vec::new()),
            stop,
            attempts,
            refused,
            writer_state,
            cut: Arc::new(AtomicU64::new(u64::MAX)),
            phases: Arc::new(std::sync::Mutex::new(Vec::new())),
            acknowledgements,
            writer,
            app,
            target: target.into(),
        }
    }
    pub(crate) fn refuse_at_cap(mut self) -> Self {
        self.busy = true;
        self
    }
    pub(crate) async fn observe_phases(&self, manager: &Arc<flapjack::IndexManager>) -> impl Drop {
        use std::sync::atomic::Ordering;
        let (target, path, attempts, refused, cut, phases, acks) = (
            self.target.clone(),
            manager.base_path.join(&self.target),
            self.attempts.clone(),
            self.refused.clone(),
            self.cut.clone(),
            self.phases.clone(),
            self.acknowledgements.clone(),
        );
        let (release, released) = std::sync::mpsc::channel();
        let probe = Arc::new(HttpDrainProbe {
            pause: self.pause.clone(),
            active: self.active.clone(),
            attempts: self.attempts.clone(),
            refused: self.refused.clone(),
            writer_state: self.writer_state.clone(),
            armed: std::sync::atomic::AtomicBool::new(false),
            held: std::sync::atomic::AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release,
            writes: std::sync::Mutex::new(Vec::new()),
        });
        let hprobe = probe.clone();
        let released = std::sync::Mutex::new(released);
        let commit = flapjack::index::manager::replacement_overlay_test_support::before_http_commit(
            &target,
            Arc::new(move |_| {
                if hprobe.armed.swap(false, Ordering::SeqCst) {
                    hprobe.held.store(true, Ordering::SeqCst);
                    hprobe.entered.notify_one();
                    run_http_model_checkpoint(|| {
                        released
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10))
                            .unwrap();
                    });
                    hprobe.held.store(false, Ordering::SeqCst);
                }
            }),
        );
        probe
            .admit_held(self.app.clone(), target.clone(), "baseline", acks.clone())
            .await;
        enum Control {
            Prefix(usize, std::sync::mpsc::Sender<()>),
            Drain(&'static str),
        }
        let (send, mut receive) = std::sync::mpsc::channel::<Control>();
        let controller_probe = probe.clone();
        let (router, name, accepted) = (self.app.clone(), target.clone(), acks.clone());
        let busy = self.busy;
        let (drained, controller_manager) = (phases.clone(), manager.clone());
        let controller = tokio::spawn(async move {
            loop {
                let control = match tokio::task::spawn_blocking(move || {
                    let result = receive.recv();
                    (result, receive)
                })
                .await
                .unwrap()
                {
                    (Ok(value), next) => {
                        receive = next;
                        value
                    }
                    (Err(_), _) => break,
                };
                let (pass, done) = match control {
                    Control::Prefix(pass, done) => (pass, done),
                    Control::Drain(phase) => {
                        tokio::time::timeout(Duration::from_secs(10),async {
                            while !flapjack::index::manager::replacement_overlay_test_support::http_queue_is_draining(&controller_manager,&name) {tokio::task::yield_now().await;}
                        }).await.expect("drain must close the queue while the admitted write is still held");
                        controller_probe.drain();
                        drained
                            .lock()
                            .unwrap()
                            .push(format!("overlay-{phase}-inflight"));
                        continue;
                    }
                };
                if pass == 1 || busy {
                    let bodies=(0..64).map(|n|json!({"objectID":format!("large-tail-{pass}-{n}"),"payload":"x".repeat(64*1024)})).collect::<Vec<_>>();
                    let payload = json!({"requests":bodies.iter().map(|body|json!({"action":"addObject","body":body})).collect::<Vec<_>>()});
                    assert!(
                        payload.to_string().len() > 4 * 1024 * 1024,
                        "fixture must cross the prefix continuation bound"
                    );
                    let (status, reply) = call(
                        &router,
                        "POST",
                        &format!("/1/indexes/{name}/batch"),
                        payload,
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{reply}");
                    wait_index_task(&router, &name, &reply).await;
                    accepted
                        .lock()
                        .unwrap()
                        .extend(bodies.into_iter().map(|body| {
                            (
                                reply["taskID"].as_u64().unwrap(),
                                body["objectID"].as_str().unwrap().into(),
                                Some(body),
                            )
                        }));
                } else if pass == 2 {
                    controller_probe
                        .admit_held(router.clone(), name.clone(), "final", accepted.clone())
                        .await;
                } else {
                    panic!("a bounded tail must continue once, not restart its prefix");
                }
                done.send(()).unwrap();
            }
            let writes = std::mem::take(&mut *controller_probe.writes.lock().unwrap());
            for write in writes {
                write.await.unwrap();
            }
        });
        let passes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = manager.set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
            if name != target {
                return;
            }
            if matches!(
                phase,
                "overlay-baseline-draining" | "overlay-fence-draining"
            ) {
                send.send(Control::Drain(if phase == "overlay-baseline-draining" {
                    "baseline"
                } else {
                    "fence"
                }))
                .unwrap();
                phases.lock().unwrap().push(phase.into());
                return;
            }
            if phase == "overlay-replay-window" {
                assert!(
                    !phases.lock().unwrap().iter().any(|p| p == phase),
                    "a continuation must not rebuild from the original cut"
                );
                phases.lock().unwrap().push(phase.into());
                return;
            }
            if !matches!(
                phase,
                "overlay-baseline-drained" | "overlay-prefix-prepared" | "overlay-fence-drained"
            ) {
                return;
            }
            if phase == "overlay-baseline-drained" {
                cut.store(
                    flapjack::index::oplog::read_committed_seq(&path),
                    Ordering::SeqCst,
                );
            }
            if phase == "overlay-prefix-prepared" {
                let pass = passes.fetch_add(1, Ordering::SeqCst) + 1;
                let (done, finished) = std::sync::mpsc::channel();
                send.send(Control::Prefix(pass, done)).unwrap();
                run_http_model_checkpoint(|| {
                    finished.recv_timeout(Duration::from_secs(10)).unwrap();
                });
            } else {
                let before = refused.load(Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                run_http_model_checkpoint(|| {
                    while refused.load(Ordering::SeqCst) == before {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "HTTP writer never crossed {phase}; attempts={}",
                            attempts.load(Ordering::SeqCst)
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
            phases.lock().unwrap().push(phase.into());
        }));
        self.controllers.lock().unwrap().push(controller);
        struct Guards<C, H> {
            _hook: H,
            _commit: C,
        }
        impl<C, H> Drop for Guards<C, H> {
            fn drop(&mut self) {}
        }
        Guards {
            _commit: commit,
            _hook: hook,
        }
    }
    pub(crate) async fn finish(
        self,
        manager: &Arc<flapjack::IndexManager>,
        staged: impl IntoIterator<Item = Value>,
        root: &TempDir,
    ) {
        self.finish_with_follow_up(manager, staged, root, || async { None })
            .await;
    }
    pub(crate) async fn finish_with_follow_up<F, Fut>(
        self,
        manager: &Arc<flapjack::IndexManager>,
        staged: impl IntoIterator<Item = Value>,
        root: &TempDir,
        follow_up: F,
    ) where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<Vec<Value>>>,
    {
        use std::{
            collections::{BTreeMap, BTreeSet},
            sync::atomic::Ordering,
        };
        self.stop.store(true, Ordering::SeqCst);
        self.writer.await.unwrap();
        for controller in self.controllers.into_inner().unwrap() {
            controller.await.unwrap();
        }
        let acknowledged = self.acknowledgements.lock().unwrap().clone();
        let phases = self.phases.lock().unwrap().clone();
        assert_http_model_phases(self.busy, &phases, self.refused.load(Ordering::SeqCst));
        let cut = self.cut.load(Ordering::SeqCst);
        assert_ne!(cut, u64::MAX);
        let mut expected: BTreeMap<String, Value> = staged
            .into_iter()
            .map(|body| (body["objectID"].as_str().unwrap().into(), body))
            .collect();
        let rows = manager
            .get_existing_oplog(&self.target)
            .unwrap()
            .unwrap()
            .read_since(0)
            .unwrap();
        let mut seen = BTreeSet::new();
        for (task, id, body) in &acknowledged {
            let key = manager.get_task(&task.to_string()).unwrap().id;
            let matches = rows
                .iter()
                .filter(|row| {
                    row.payload["_flapjack_task_id"] == key
                        && (row.payload["objectID"]
                            .as_str()
                            .or_else(|| row.payload["body"]["objectID"].as_str())
                            == Some(id.as_str()))
                })
                .collect::<Vec<_>>();
            assert_eq!(matches.len(), 1, "task={task} id={id} phases={phases:?}");
            let row = matches[0];
            if id == "in-flight-baseline" {
                assert!(
                    row.seq <= cut,
                    "the capture drain must include the already admitted write"
                );
            }
            if id == "in-flight-final" {
                assert!(
                    row.seq > cut,
                    "the final admitted write belongs to the overlay"
                );
            }
            assert!(seen.insert(row.seq));
            if self.busy || row.seq > cut {
                match body {
                    Some(body) => {
                        expected.insert(id.clone(), body.clone());
                    }
                    None => {
                        expected.remove(id);
                    }
                }
            }
            wait_index_task(&self.app, &self.target, &json!({"taskID":task})).await;
        }
        let mut all: BTreeSet<_> = expected.keys().cloned().collect();
        all.extend(acknowledged.iter().map(|(_, id, _)| id.clone()));
        assert_model_http_generation(&self.app, &self.target, &expected, &all, &acknowledged).await;
        assert_eq!(
            manager.tenant_durable_doc_count(&self.target).unwrap(),
            expected.len() as u64
        );
        eprintln!("HTTP_OVERLAY_MODEL target={} seed=0x5eed20261209 cut={cut} acknowledgements={} refused={} phases={phases:?}",self.target,acknowledged.len(),self.refused.load(Ordering::SeqCst));
        assert_http_model_next_generation(
            &self.app,
            &self.target,
            &mut expected,
            &mut all,
            &acknowledged,
            manager,
            follow_up().await,
        )
        .await;
        manager.graceful_shutdown().await;
        manager.unload(&self.target).unwrap();
        let state = TestStateBuilder::new(root).with_analytics().build_shared();
        let restarted = state.manager.clone();
        restarted.repair_publications_before_serve().unwrap();
        let router = build_test_router_for_state(state, root, None, root.path());
        assert_model_http_generation(&router, &self.target, &expected, &all, &acknowledged).await;
        for (task, _, _) in acknowledged {
            wait_index_task(&router, &self.target, &json!({"taskID":task})).await;
        }
        assert_eq!(
            restarted.tenant_durable_doc_count(&self.target).unwrap(),
            expected.len() as u64
        );
        restarted.graceful_shutdown().await;
    }
}

async fn assert_model_pause_yields_an_unaccepted_retry(stop_while_paused: bool) {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    #[derive(Default)]
    struct Stub {
        reject: AtomicBool,
        next: AtomicU64,
        accepted: std::sync::Mutex<Vec<Value>>,
        refused: std::sync::Mutex<Option<Value>>,
    }
    async fn batch(
        axum::extract::State(stub): axum::extract::State<Arc<Stub>>,
        axum::Json(body): axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        if stub.reject.load(Ordering::SeqCst) {
            *stub.refused.lock().unwrap() = Some(body);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"status":503})),
            )
        } else {
            stub.accepted.lock().unwrap().push(body);
            let task = stub.next.fetch_add(1, Ordering::SeqCst) + 1;
            // Stop accepting at a fixed RNG position. The next two operations
            // choose different IDs, so restarting the outer loop cannot pass.
            if task == 8 {
                stub.reject.store(true, Ordering::SeqCst);
            }
            (StatusCode::OK, axum::Json(json!({"taskID":task})))
        }
    }
    let stub = Arc::new(Stub::default());
    let app = Router::new()
        .route("/1/indexes/:index/batch", axum::routing::post(batch))
        .route(
            "/1/indexes/:index/task/:task",
            axum::routing::get(|| async { axum::Json(json!({"status":"published"})) }),
        )
        .with_state(stub.clone());
    let model = ContinuousOverlayModel::start(app, "pause-model", &["a", "b", "c", "d"]).await;
    stub.reject.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), async {
        while model.refused.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    model.pause.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), async {
        while model.active.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("an unaccepted retry must yield to pause, without waiting for admission to reopen");
    let before = stub.accepted.lock().unwrap().len();
    assert_eq!(before, 8);
    assert_eq!(model.acknowledgements.lock().unwrap().len(), before);
    let pending = stub.refused.lock().unwrap().clone().unwrap();
    if stop_while_paused {
        model.stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(1), model.writer)
            .await
            .unwrap()
            .unwrap();
        assert!(!model.active.load(Ordering::SeqCst));
        assert_eq!(stub.accepted.lock().unwrap().len(), before);
        assert_eq!(model.acknowledgements.lock().unwrap().len(), before);
        return;
    }
    stub.reject.store(false, Ordering::SeqCst);
    model.pause.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), async {
        while stub.accepted.lock().unwrap().len() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    model.stop.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), model.writer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stub.accepted.lock().unwrap()[before],
        pending,
        "resume the same unaccepted operation, including its body and chosen object ID"
    );
    assert!(!model.active.load(Ordering::SeqCst));
    assert!(model.acknowledgements.lock().unwrap().len() > before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_model_pause_yields_an_unaccepted_retry() {
    assert_model_pause_yields_an_unaccepted_retry(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn replacement_overlay_model_checkpoint_runs_on_native_current_thread_runtime() {
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let worker = tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async move {
                run_http_model_checkpoint(|| {
                    let _ = entered.send(());
                    released.recv_timeout(Duration::from_secs(2)).unwrap();
                });
            });
    });
    let observed = tokio::time::timeout(Duration::from_secs(1), observed).await;
    // Release and join BEFORE any assertion, including the old helper's panic.
    let _ = release.send(());
    let completed = tokio::time::timeout(Duration::from_secs(3), worker).await;
    assert!(
        matches!(completed, Ok(Ok(()))),
        "native checkpoint worker failed: {completed:?}"
    );
    assert!(
        matches!(observed, Ok(Ok(()))),
        "native checkpoint was not reached: {observed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn replacement_overlay_model_checkpoint_allows_controller_progress() {
    let (release, waiting) = std::sync::mpsc::channel();
    let entered = Arc::new(tokio::sync::Notify::new());
    let started = entered.clone();
    let checkpoint = tokio::spawn(async move {
        started.notify_one();
        run_http_model_checkpoint(|| {
            waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        });
    });
    entered.notified().await;
    let controller = tokio::spawn(async move {
        let _ = release.send(());
    });
    tokio::time::timeout(Duration::from_secs(1), checkpoint)
        .await
        .expect("the checkpoint must let its controller run on the same runtime")
        .unwrap();
    controller.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_model_stop_while_paused_leaves_no_writer() {
    assert_model_pause_yields_an_unaccepted_retry(true).await;
}

async fn assert_http_model_suggestions(busy: bool, in_process: bool) {
    let target = if busy {
        "http-suggestions-busy"
    } else {
        "http-suggestions-overlay"
    };
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = build_test_router_for_state(state.clone(), &root, None, root.path());
    put(&app, "source", "source-kept", json!({"marker":"source"})).await;
    put(&app, target, "old", json!({"marker":"old"})).await;
    recorded_searches(root.path());
    let model = ContinuousOverlayModel::start(
        app.clone(),
        target,
        &["amber", "zinc", "http-model-2", "http-model-3"],
    )
    .await;
    let model = if busy { model.refuse_at_cap() } else { model };
    let hook = model.observe_phases(&state.manager).await;
    let (status, reply) = call(
        &app,
        "POST",
        "/1/configs",
        json!({"indexName":target,"sourceIndices":[{"indexName":"source"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, result) = call(
                &app,
                "GET",
                &format!("/1/configs/{target}/status"),
                Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            if result["isRunning"] == false {
                assert_eq!(
                    result["lastSuccessfulBuiltAt"].is_string(),
                    !busy,
                    "{result}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    if busy {
        let logs = flapjack::query_suggestions::QsConfigStore::new(root.path()).read_logs(target);
        assert!(
            logs.iter().any(|entry| entry.level == "ERROR"
                && entry.message.contains("Build failed:")
                && entry.message.contains("Retry the replacement")),
            "{logs:?}"
        );
    }
    drop(hook);
    let successful = vec![
        json!({"objectID":"amber","query":"amber","nb_words":1,"popularity":3,"source":{"exact_nb_hits":0}}),
        json!({"objectID":"zinc","query":"zinc","nb_words":1,"popularity":2,"source":{"exact_nb_hits":0}}),
    ];
    let staged = if busy {
        vec![json!({"objectID":"old","marker":"old"})]
    } else {
        successful.clone()
    };
    if in_process {
        model
            .finish_with_follow_up(&state.manager, staged, &root, || async {
                if !busy {
                    return None;
                }

                let (status, reply) = call(
                    &app,
                    "POST",
                    &format!("/1/configs/{target}/build"),
                    json!({}),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{reply}");
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let (_, result) = call(
                            &app,
                            "GET",
                            &format!("/1/configs/{target}/status"),
                            Value::Null,
                        )
                        .await;
                        if result["isRunning"] == false {
                            assert!(result["lastSuccessfulBuiltAt"].is_string(), "{result}");
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(state.manager.tenant_durable_doc_count(target).unwrap(), 2);

                Some(successful)
            })
            .await;
    } else {
        model.finish(&state.manager, staged, &root).await;
    }
    if busy && !in_process {
        let fresh = TestStateBuilder::new(&root).with_analytics().build_shared();
        let app = build_test_router_for_state(fresh.clone(), &root, None, root.path());
        let (status, reply) = call(
            &app,
            "POST",
            &format!("/1/configs/{target}/build"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (_, result) = call(
                    &app,
                    "GET",
                    &format!("/1/configs/{target}/status"),
                    Value::Null,
                )
                .await;
                if result["isRunning"] == false {
                    assert!(result["lastSuccessfulBuiltAt"].is_string(), "{result}");
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(fresh.manager.tenant_durable_doc_count(target).unwrap(), 2);
        fresh.manager.graceful_shutdown().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_suggestions_busy_retry_in_same_process() {
    assert_http_model_suggestions(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_http_model_suggestions_crosses_every_admission_phase() {
    assert_http_model_suggestions(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_suggestions_busy_log_then_retry_succeeds() {
    assert_http_model_suggestions(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_overlay_empty_cut_crash_inside_extra_pass_resumes() {
    const CHILD_ROOT: &str = "FJ_OVERLAY_EMPTY_CUT_CRASH_ROOT";
    if let Some(path) = std::env::var_os(CHILD_ROOT) {
        let state = TestStateBuilder::at_path(std::path::Path::new(&path))
            .with_analytics()
            .build_shared();
        state.manager.create_tenant("live").unwrap();
        let baseline = state
            .manager
            .capture_replacement_staging_baseline("live")
            .await
            .unwrap();
        assert_eq!(baseline.value(), 0);
        std::fs::write(
            std::path::Path::new(&path).join("baseline.json"),
            serde_json::to_vec(&baseline.persistent_proof().unwrap()).unwrap(),
        )
        .unwrap();
        let stage =
            prepare_review_fixture(&state.manager, vec![json!({"objectID":"staged"})]).await;
        let passes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered, receive) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let released = std::sync::Mutex::new(released);
        let hook =
            state
                .manager
                .set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
                    if name == "live" && phase == "overlay-prefix-prepared" {
                        if passes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                            std::process::exit(74); // actual process death: no Drop cleanup
                        }
                        entered.send(()).unwrap();
                        released
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(20))
                            .unwrap();
                    }
                }));
        let manager = state.manager.clone();
        let controller = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                receive.recv_timeout(Duration::from_secs(20)).unwrap()
            })
            .await
            .unwrap();
            let rows = (0..64)
                .map(|n| {
                    flapjack::Document::from_json(&json!({
                "objectID":format!("tail-{n}"),"payload":"x".repeat(65536),"mark":"acknowledged"
            })).unwrap()
                })
                .collect();
            manager.add_documents_durable("live", rows).await.unwrap();
            release.send(()).unwrap();
        });
        state
            .manager
            .replace_index_contents_from_pre_staged(stage, "live", baseline)
            .await
            .unwrap();
        controller.await.unwrap();
        drop(hook);
        panic!("child must die inside its second prefix pass");
    }
    let root = TempDir::new().unwrap();
    let mut child=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact","handlers::replacement_overlay_facts_tests::replacement_overlay_empty_cut_crash_inside_extra_pass_resumes","--nocapture"])
        .env(CHILD_ROOT,root.path()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        child.kill().unwrap();
        let _ = child.wait();
        panic!("crash child timed out")
    });
    assert_eq!(status.code(), Some(74));
    let proof: flapjack::index::manager::publication::PublicationStagingBaselineProof =
        serde_json::from_slice(&std::fs::read(root.path().join("baseline.json")).unwrap()).unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.repair_publications_before_serve().unwrap();
    let baseline = proof.baseline();
    assert_eq!(baseline.value(), 0);
    state
        .manager
        .validate_replacement_staging_baseline("live", baseline)
        .await
        .unwrap();
    let stage =
        prepare_review_fixture(&state.manager, vec![json!({"objectID":"resumed-stage"})]).await;
    state
        .manager
        .replace_index_contents_from_pre_staged(stage, "live", baseline)
        .await
        .unwrap();
    assert_eq!(state.manager.tenant_durable_doc_count("live").unwrap(), 65);
    for n in 0..64 {
        assert_eq!(
            state
                .manager
                .get_document("live", &format!("tail-{n}"))
                .unwrap()
                .unwrap()
                .to_json()["mark"],
            "acknowledged"
        );
    }
    assert!(state
        .manager
        .get_document("live", "resumed-stage")
        .unwrap()
        .is_some());
    state.manager.graceful_shutdown().await;
}
