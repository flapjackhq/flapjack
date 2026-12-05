use super::*;
use axum::routing::{get, put};
use std::sync::{Mutex, OnceLock};
use tokio::sync::Notify;

type CopyPause = (Arc<Notify>, Arc<Notify>);
static COPY_PAUSES: OnceLock<Mutex<BTreeMap<PathBuf, CopyPause>>> = OnceLock::new();

pub(in crate::handlers::indices) async fn before_copy_log(base: &FsPath) {
    let pause = COPY_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(base)
        .cloned();
    if let Some((entered, release)) = pause {
        entered.notify_one();
        release.notified().await;
    }
}

struct PauseGuard(PathBuf);

impl Drop for PauseGuard {
    fn drop(&mut self) {
        COPY_PAUSES.get().unwrap().lock().unwrap().remove(&self.0);
    }
}

async fn http_task(state: Arc<AppState>, index: &str, task: &Value) -> Value {
    let response = Router::new()
        .route(
            "/1/indexes/:index/task/:task",
            get(crate::handlers::get_task_for_index),
        )
        .with_state(state)
        .oneshot(
            Request::builder()
                .uri(format!("/1/indexes/{index}/task/{}", task["taskID"]))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

async fn assert_not_listed(state: Arc<AppState>, index: &str) {
    let response = Router::new()
        .route("/1/indexes", get(list_indices))
        .with_state(state)
        .oneshot(
            Request::builder()
                .uri("/1/indexes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_json(response).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["name"] != index));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_source_logs_before_a_queued_delete_or_move_can_retire_its_source() {
    use flapjack_replication::{
        config::{NodeConfig, PeerConfig},
        manager::ReplicationManager,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    for retirement in ["delete", "move_and_recreate"] {
        let peer = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/internal/replicate"))
            .respond_with(|request: &wiremock::Request| {
                let body: Value = request.body_json().unwrap();
                let seq = body["ops"].as_array().unwrap().last().unwrap()["seq"]
                    .as_u64()
                    .unwrap();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"tenant_id":body["tenant_id"],"acked_seq":seq}))
            })
            .mount(&peer)
            .await;
        let tmp = TempDir::new().unwrap();
        let replication = ReplicationManager::new(
            NodeConfig {
                node_id: "copy-test".into(),
                bind_addr: "127.0.0.1:7700".into(),
                advertise_addr: None,
                bootstrap_peer: None,
                peers: vec![PeerConfig {
                    node_id: "peer".into(),
                    addr: peer.uri(),
                }],
            },
            None,
            tmp.path().to_owned(),
        );
        let state = TestStateBuilder::new(&tmp)
            .with_replication_manager(replication)
            .build_shared();
        populated(&state, "source", &["source-1", "source-2"]).await;
        populated(&state, "destination", &["old"]).await;
        let pause = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        COPY_PAUSES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(tmp.path().to_owned(), pause.clone());
        let guard = PauseGuard(tmp.path().to_owned());
        let task = spawn_copy(state.clone(), "source", "destination");
        timeout(Duration::from_secs(5), pause.0.notified())
            .await
            .unwrap();
        let worker = state.clone();
        let entered = Arc::new(Notify::new());
        let started = entered.clone();
        let retire = tokio::spawn(async move {
            started.notify_one();
            if retirement == "delete" {
                worker
                    .manager
                    .delete_tenant(&"source".to_owned())
                    .await
                    .unwrap();
            } else {
                worker
                    .manager
                    .move_index("source", "moved-away")
                    .await
                    .unwrap();
                populated(&worker, "source", &["new-incarnation"]).await;
            }
        });
        entered.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let retired_before_append = retire.is_finished();
        pause.1.notify_one();
        let (status, body) = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), retire)
            .await
            .unwrap()
            .unwrap();
        drop(guard);
        assert_eq!(status, StatusCode::OK, "{retirement}: {body}");
        published(&state, &body, true);
        assert!(
            !retired_before_append,
            "source retirement passed the copy's log boundary"
        );
        assert_eq!(ids(&state, "destination"), ["source-1", "source-2"]);
        timeout(Duration::from_secs(5), async {
            loop {
                if peer
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| {
                        let value: Value = request.body_json().unwrap();
                        value["tenant_id"] == "source"
                            && value["ops"].as_array().unwrap().iter().any(|op| {
                                op["op_type"] == "copy_index"
                                    && op["payload"]["destination"] == "destination"
                            })
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if retirement == "delete" {
            assert!(!tmp.path().join("source").exists());
            assert_not_listed(state.clone(), "source").await;
            let before = tree_bytes(&tmp.path().join("destination"));
            let (status, body) =
                copy(state.clone(), "source", "destination", Some(true), None).await;
            assert_eq!(status, StatusCode::OK);
            published(&state, &body, false);
            assert!(tree_bytes(&tmp.path().join("destination")) == before);
        } else {
            assert_eq!(ids(&state, "source"), ["new-incarnation"]);
            assert!(!state
                .manager
                .get_oplog("source")
                .unwrap()
                .read_since(0)
                .unwrap()
                .iter()
                .any(|entry| entry.op_type == "copy_index"));
            let old = flapjack::index::oplog::OpLog::open(
                &tmp.path().join("moved-away/oplog"),
                "moved-away",
                "test",
            )
            .unwrap();
            assert!(old
                .read_since(0)
                .unwrap()
                .iter()
                .any(|entry| entry.op_type == "copy_index"));
        }
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn plain_copy_keeps_legacy_append_after_source_delete_or_clear() {
    for retirement in ["delete", "clear"] {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        populated(&state, "source", &["copied"]).await;
        populated(&state, "destination", &["old"]).await;
        let pause = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        COPY_PAUSES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(tmp.path().to_owned(), pause.clone());
        let guard = PauseGuard(tmp.path().to_owned());
        let worker = state.clone();
        let task =
            tokio::spawn(async move { copy(worker, "source", "destination", None, None).await });
        timeout(Duration::from_secs(5), pause.0.notified())
            .await
            .unwrap();
        if retirement == "delete" {
            state
                .manager
                .delete_tenant(&"source".to_owned())
                .await
                .unwrap();
        } else {
            state.manager.clear_index_documents("source").await.unwrap();
        }
        pause.1.notify_one();
        let (status, body) = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        drop(guard);
        assert_eq!(status, StatusCode::OK, "{retirement}: {body}");
        assert!(body.get("copied").is_none());
        assert_eq!(ids(&state, "destination"), ["copied"]);
        if retirement == "delete" {
            // The deleted source has no log to append to; its row is skipped
            // rather than recreating the source's folder.
            assert!(state.manager.get_oplog("source").is_none());
            assert!(!tmp.path().join("source").exists());
        } else {
            assert!(state
                .manager
                .get_oplog("source")
                .unwrap()
                .read_since(0)
                .unwrap()
                .iter()
                .any(|entry| entry.op_type == "copy_index"));
        }
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn unconfigured_analytics_without_publication_does_not_change_absent_delete() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let config = flapjack::analytics::AnalyticsConfig::for_data_dir(tmp.path());
    state.manager.set_analytics_config(config.clone());
    let marker = config
        .target_artifact_paths("ghost")
        .events_dir
        .join("retained.parquet");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"retained events").unwrap();
    let before = tree_bytes(tmp.path());
    let (status, body) = delete_over_http(state.clone(), "ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(tree_bytes(tmp.path()) == before);
    assert!(!tmp.path().join(".publication/ghost").exists());
    state.manager.create_tenant("ghost").unwrap();
    assert!(tmp.path().join("ghost/meta.json").is_file());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn ordinary_repeated_delete_keeps_legacy_pending_cleanup_without_collector() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "ordinary", &["kept"]).await;
    assert_eq!(
        delete_over_http(state.clone(), "ordinary").await.0,
        StatusCode::OK
    );
    assert_ne!(
        std::fs::read(tmp.path().join(".publication/ordinary/epoch")).unwrap(),
        b"0"
    );
    let (status, body) = delete_over_http(state.clone(), "ordinary").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let error = state
        .manager
        .create_tenant("ordinary")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("blocked by pending analytics deletion"),
        "{error}"
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn lock_only_names_can_be_created_written_and_deleted_normally() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let namespace = tmp.path().join(".publication/ghost");
    std::fs::create_dir_all(&namespace).unwrap();
    std::fs::write(namespace.join("epoch.lock"), b"").unwrap();
    populated(&state, "ghost", &["kept"]).await;
    assert_eq!(ids(&state, "ghost"), ["kept"]);
    assert_eq!(
        delete_over_http(state.clone(), "ghost").await.0,
        StatusCode::OK
    );
    assert!(!tmp.path().join("ghost").exists());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn never_created_delete_then_guarded_copy_keeps_legacy_absence() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    assert_eq!(
        delete_over_http(state.clone(), "ghost").await.0,
        StatusCode::NOT_FOUND
    );
    // On current main, this ordinary DELETE creates no namespace at all.
    assert!(!tmp.path().join(".publication/ghost").exists());
    populated(&state, "destination", &["kept"]).await;
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, false);
    assert_eq!(ids(&state, "destination"), ["kept"]);
    state.manager.graceful_shutdown().await;
}
#[tokio::test]
async fn require_source_oplog_only_directory_is_not_an_index() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "destination", &["keep"]).await;
    let root = tmp.path().join("destination");
    for name in [
        "settings.json",
        "rules.json",
        "synonyms.json",
        "future-resource.json",
    ] {
        let value = if name == "rules.json" || name == "synonyms.json" {
            "[]"
        } else {
            "{}"
        };
        std::fs::write(root.join(name), value).unwrap();
    }
    assert_eq!(ids(&state, "destination"), ["keep"]);
    std::fs::create_dir(tmp.path().join("ghost")).unwrap();
    drop(
        flapjack::index::oplog::OpLog::open(&tmp.path().join("ghost/oplog"), "ghost", "test")
            .unwrap(),
    );
    let source_before = tree_bytes(&tmp.path().join("ghost"));
    let before = tree_bytes(&root);
    for _ in 0..2 {
        let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
        assert_eq!(status, StatusCode::OK);
        published(&state, &body, false);
        assert!(tree_bytes(&root) == before);
        assert!(tree_bytes(&tmp.path().join("ghost")) == source_before);
        assert_eq!(ids(&state, "destination"), ["keep"]);
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_noop_allows_first_write_copy_and_restart() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, false);
    assert_eq!(
        http_task(state.clone(), "destination", &body).await["status"],
        "published"
    );
    let response = Router::new()
        .route("/1/indexes/:index/:id", put(crate::handlers::put_object))
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/1/indexes/ghost/first")
                .header("content-type", "application/json")
                .body(Body::from(json!({"name":"Item"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let write = body_json(response).await;
    timeout(Duration::from_secs(5), async {
        while http_task(state.clone(), "ghost", &write).await["status"] != "published" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ids(&state, "ghost"), ["first"]);
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, true);
    assert_eq!(ids(&state, "destination"), ["first"]);
    state.manager.graceful_shutdown().await;
    drop(state);
    let restarted = TestStateBuilder::new(&tmp).build_shared();
    assert_eq!(ids(&restarted, "ghost"), ["first"]);
    assert_eq!(ids(&restarted, "destination"), ["first"]);
    restarted.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_noop_does_not_block_startup_snapshot_install() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, false);
    let donor_dir = TempDir::new().unwrap();
    let donor = TestStateBuilder::new(&donor_dir).build_shared();
    populated(&donor, "ghost", &["restored"]).await;
    let bytes =
        flapjack::index::snapshot::export_to_bytes(&donor_dir.path().join("ghost")).unwrap();
    crate::startup_catchup::restore_snapshot_bytes(&state.manager, "ghost", bytes)
        .await
        .expect("a no-op may not poison the real snapshot/startup catch-up owner");
    assert_eq!(ids(&state, "ghost"), ["restored"]);
    donor.manager.graceful_shutdown().await;
    state.manager.graceful_shutdown().await;
    drop(state);
    let restarted = TestStateBuilder::new(&tmp).build_shared();
    assert_eq!(ids(&restarted, "ghost"), ["restored"]);
    restarted.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_rejects_move_and_missing_source_scoped_copy_before_any_effect() {
    // An unscoped ordinary move accepts requireSource (pending-task move); a
    // scoped move with it is still refused before any effect.
    for operation in ["move", "copy"] {
        for required in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            populated(&state, "destination", &["old"]).await;
            assert_eq!(ids(&state, "destination"), ["old"]);
            let mut request =
                json!({"operation":operation,"destination":"destination","requireSource":required});
            if operation == "move" {
                populated(&state, "source", &["kept"]).await;
                assert_eq!(ids(&state, "source"), ["kept"]);
            }
            request["scope"] = json!(["settings"]);
            let before = tree_bytes(tmp.path());
            let response = Router::new()
                .route("/1/indexes/:index/operation", post(operation_index))
                .with_state(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/1/indexes/source/operation")
                        .header("content-type", "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = body_json(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["status"], 400);
            assert!(body["message"].as_str().unwrap().contains("unscoped copy"));
            assert!(body.get("taskID").is_none());
            assert!(tree_bytes(tmp.path()) == before);
            state.manager.graceful_shutdown().await;
        }
    }
}

async fn lock_only_source_is_vacant(origin: &str) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "destination", &["keep"]).await;
    assert_eq!(ids(&state, "destination"), ["keep"]);
    let namespace = tmp.path().join(".publication/ghost");
    match origin {
        "move" => {
            populated(&state, "ghost", &["moved"]).await;
            state
                .manager
                .move_index("ghost", "moved-away")
                .await
                .unwrap();
        }
        "failed_create" => {
            #[cfg(unix)]
            {
                // A dangling target fails mkdir after admission, even as root.
                std::os::unix::fs::symlink(
                    tmp.path().join("missing-parent/child"),
                    tmp.path().join("ghost"),
                )
                .unwrap();
                let result = state.manager.create_tenant("ghost");
                std::fs::remove_file(tmp.path().join("ghost")).unwrap();
                assert!(result.is_err(), "creation must fail after admission");
                assert!(namespace.join("epoch.lock").is_file());
            }
        }
        "older_build" => {
            std::fs::create_dir_all(&namespace).unwrap();
            std::fs::write(namespace.join("epoch.lock"), b"").unwrap();
        }
        "interrupted_initialization" => std::fs::create_dir_all(&namespace).unwrap(),
        _ => unreachable!(),
    }
    assert!(!tmp.path().join("ghost").exists());
    assert!(!namespace.join("epoch").exists());
    let before = tree_bytes(&tmp.path().join("destination"));
    for _ in 0..2 {
        let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
        assert_eq!(status, StatusCode::OK, "{origin}: {body}");
        published(&state, &body, false);
        assert!(tree_bytes(&tmp.path().join("destination")) == before);
        assert!(!tmp.path().join("ghost").exists());
        assert_eq!(std::fs::read(namespace.join("epoch")).unwrap(), b"0");
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_move_residue_is_vacant() {
    lock_only_source_is_vacant("move").await;
}

#[cfg(unix)]
#[tokio::test]
async fn require_source_failed_create_residue_is_vacant() {
    lock_only_source_is_vacant("failed_create").await;
}

#[tokio::test]
async fn require_source_older_lock_only_residue_is_vacant() {
    lock_only_source_is_vacant("older_build").await;
}

#[tokio::test]
async fn require_source_interrupted_initialization_is_vacant() {
    lock_only_source_is_vacant("interrupted_initialization").await;
}

#[tokio::test]
async fn require_source_can_copy_to_a_lock_only_destination() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["copied"]).await;
    let namespace = tmp.path().join(".publication/destination");
    std::fs::create_dir_all(&namespace).unwrap();
    std::fs::write(namespace.join("epoch.lock"), b"").unwrap();
    let (status, body) = copy(state.clone(), "source", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    published(&state, &body, true);
    assert_eq!(ids(&state, "destination"), ["copied"]);
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_both_missing_leave_only_stable_zero_epoch_metadata() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, false);
    let root = tmp.path().join(".publication");
    let expected = BTreeMap::from([
        (PathBuf::from("ghost/epoch"), b"0".to_vec()),
        (PathBuf::from("ghost/epoch.lock"), Vec::new()),
        (PathBuf::from("destination/epoch"), b"0".to_vec()),
        (PathBuf::from("destination/epoch.lock"), Vec::new()),
    ]);
    assert_eq!(tree_bytes(&root), expected);
    let modified = expected
        .keys()
        .map(|p| {
            (
                p.clone(),
                std::fs::metadata(root.join(p)).unwrap().modified().unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, false);
    assert_eq!(tree_bytes(&root), expected);
    for (path, time) in modified {
        assert_eq!(
            std::fs::metadata(root.join(path))
                .unwrap()
                .modified()
                .unwrap(),
            time
        );
    }
    assert!(!tmp.path().join("ghost").exists());
    assert!(!tmp.path().join("destination").exists());
}

async fn delete_over_http(state: Arc<AppState>, index: &str) -> (StatusCode, Value) {
    let response = Router::new()
        .route("/1/indexes/:index", axum::routing::delete(delete_index))
        .with_state(state)
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/1/indexes/{index}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status(), body_json(response).await)
}

#[tokio::test]
async fn require_source_noop_delete_matches_aborted_first_snapshot_with_and_without_collector() {
    use flapjack::index::manager::publication::{PreStagedPublication, PublicationTarget};
    for configured in [false, true] {
        let mut responses = Vec::new();
        for origin in ["aborted_snapshot", "guarded_noop"] {
            let tmp = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&tmp).build_shared();
            if configured {
                state.manager.set_analytics_collector(
                    flapjack::analytics::AnalyticsCollector::new(
                        flapjack::analytics::AnalyticsConfig::for_data_dir(tmp.path()),
                    ),
                );
            }
            if origin == "aborted_snapshot" {
                for name in ["ghost", "destination"] {
                    PreStagedPublication::prepare_for_vacant_target(
                        tmp.path(),
                        PublicationTarget::new(name).unwrap(),
                    )
                    .unwrap()
                    .abort()
                    .unwrap();
                }
            } else {
                let (status, body) =
                    copy(state.clone(), "ghost", "destination", Some(true), None).await;
                assert_eq!(status, StatusCode::OK);
                published(&state, &body, false);
            }
            for name in ["ghost", "destination"] {
                assert!(!tmp.path().join(name).exists());
                assert_eq!(
                    tree_bytes(&tmp.path().join(".publication").join(name)),
                    BTreeMap::from([
                        (PathBuf::from("epoch"), b"0".to_vec()),
                        (PathBuf::from("epoch.lock"), Vec::new()),
                    ])
                );
            }
            let response = delete_over_http(state.clone(), "ghost").await;
            if configured {
                assert_eq!(
                    response.0,
                    StatusCode::NOT_FOUND,
                    "{origin}: {}",
                    response.1
                );
                populated(&state, "ghost", &["first"]).await;
                assert_eq!(ids(&state, "ghost"), ["first"]);
                populated(&state, "source", &["replacement"]).await;
                let (status, body) = copy(state.clone(), "source", "ghost", Some(true), None).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                published(&state, &body, true);
                assert_eq!(ids(&state, "ghost"), ["replacement"]);
                assert_eq!(
                    delete_over_http(state.clone(), "ghost").await.0,
                    StatusCode::OK
                );
                assert!(!tmp.path().join("ghost").exists());
            } else {
                // This is an existing main defect, deliberately unchanged here.
                assert_eq!(
                    response.0,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "{origin}: {}",
                    response.1
                );
                let error = state
                    .manager
                    .create_tenant("ghost")
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("blocked by pending analytics deletion"),
                    "{origin}: {error}"
                );
            }
            responses.push(response);
            state.manager.graceful_shutdown().await;
        }
        assert_eq!(
            responses[0], responses[1],
            "both origins must retain identical DELETE behaviour"
        );
    }
}
