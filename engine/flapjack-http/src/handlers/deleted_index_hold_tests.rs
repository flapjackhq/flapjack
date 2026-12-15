//! After an HTTP DELETE removed an index, a write that would create that name
//! again as a side effect answers the missing-index 404 and creates nothing,
//! for as long as `FLAPJACK_DELETED_INDEX_HOLD_SECS` says (default 0: off).
//! A committed prefix makes a multi-index reply ambiguous; the held name stays absent.
use super::AppState;
use crate::test_helpers::TestStateBuilder;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

const HOLD: Duration = Duration::from_secs(300);

fn app(tmp: &TempDir, state: Arc<AppState>) -> Router {
    let analytics_collector =
        flapjack::analytics::AnalyticsCollector::new(flapjack::analytics::AnalyticsConfig {
            enabled: false,
            data_dir: tmp.path().join("analytics"),
            flush_interval_secs: 60,
            flush_size: 1000,
            retention_days: 30,
        });
    crate::router::build_router(
        state,
        None,
        analytics_collector,
        Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
        tmp.path(),
        crate::router::RouterConfig {
            cors_mode: crate::startup::CorsMode::LoopbackOnly,
            disable_dashboard: true,
            replication_api_key: None,
            api_profile: crate::api_profile::ApiProfile::Full,
        },
    )
}

async fn send_raw(app: &Router, method: &str, uri: &str, body: Body) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let (status, bytes) = send_raw(app, method, uri, Body::from(body.to_string())).await;
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// Create `name` with one record, then delete it over HTTP.
async fn create_then_delete(app: &Router, name: &str) {
    let (status, body) = send(
        app,
        "POST",
        &format!("/1/indexes/{name}/batch"),
        serde_json::json!({"requests": [{"action": "addObject", "body": {"objectID": "old"}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    let (status, body) = send(
        app,
        "DELETE",
        &format!("/1/indexes/{name}"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
}

struct CreatingWrite {
    label: &'static str,
    method: &'static str,
    path: &'static str,
    body: serde_json::Value,
}

/// Every route that creates its index as a side effect of a write.
fn creating_writes() -> Vec<CreatingWrite> {
    let rule = serde_json::json!({
        "objectID": "r1",
        "conditions": [{"pattern": "a", "anchoring": "is"}],
        "consequence": {"params": {"query": "b"}}
    });
    let synonym = serde_json::json!({"objectID": "s1", "type": "synonym", "synonyms": ["a", "b"]});
    vec![
        CreatingWrite {
            label: "records batch",
            method: "POST",
            path: "/1/indexes/@INDEX@/batch",
            body: serde_json::json!({"requests": [{"action": "addObject", "body": {"objectID": "late"}}]}),
        },
        CreatingWrite {
            label: "multi-index batch",
            method: "POST",
            path: "/1/indexes/*/batch",
            body: serde_json::json!({"requests": [{"action": "addObject", "indexName": "@INDEX@", "body": {"objectID": "late"}}]}),
        },
        CreatingWrite {
            label: "put object",
            method: "PUT",
            path: "/1/indexes/@INDEX@/late",
            body: serde_json::json!({"name": "late"}),
        },
        CreatingWrite {
            label: "add object with generated id",
            method: "POST",
            path: "/1/indexes/@INDEX@",
            body: serde_json::json!({"name": "late"}),
        },
        CreatingWrite {
            label: "partial update",
            method: "POST",
            path: "/1/indexes/@INDEX@/late/partial",
            body: serde_json::json!({"name": "late"}),
        },
        CreatingWrite {
            label: "records clear",
            method: "POST",
            path: "/1/indexes/@INDEX@/clear",
            body: serde_json::json!({}),
        },
        CreatingWrite {
            label: "batch clear action",
            method: "POST",
            path: "/1/indexes/@INDEX@/batch",
            body: serde_json::json!({"requests": [{"action": "clear"}]}),
        },
        CreatingWrite {
            label: "settings",
            method: "PUT",
            path: "/1/indexes/@INDEX@/settings",
            body: serde_json::json!({"searchableAttributes": ["name"]}),
        },
        CreatingWrite {
            label: "rule save",
            method: "PUT",
            path: "/1/indexes/@INDEX@/rules/r1",
            body: rule.clone(),
        },
        CreatingWrite {
            label: "rules batch",
            method: "POST",
            path: "/1/indexes/@INDEX@/rules/batch",
            body: serde_json::json!([rule]),
        },
        CreatingWrite {
            label: "synonym save",
            method: "PUT",
            path: "/1/indexes/@INDEX@/synonyms/s1",
            body: synonym.clone(),
        },
        CreatingWrite {
            label: "synonyms batch",
            method: "POST",
            path: "/1/indexes/@INDEX@/synonyms/batch",
            body: serde_json::json!([synonym]),
        },
    ]
}

impl CreatingWrite {
    async fn send(&self, app: &Router, name: &str) -> (StatusCode, serde_json::Value) {
        let body: serde_json::Value =
            serde_json::from_str(&self.body.to_string().replace("@INDEX@", name)).unwrap();
        send(app, self.method, &self.path.replace("@INDEX@", name), body).await
    }
}

fn assert_refused(
    tmp: &TempDir,
    write: &CreatingWrite,
    name: &str,
    (status, body): (StatusCode, serde_json::Value),
) {
    assert_eq!(status, StatusCode::NOT_FOUND, "{}: {body}", write.label);
    assert_eq!(
        body["message"],
        format!("Index '{name}' does not exist"),
        "{}: {body}",
        write.label
    );
    assert!(body.get("taskID").is_none(), "{}: {body}", write.label);
    assert!(
        !tmp.path().join(name).exists(),
        "{} must not create a folder for {name}",
        write.label
    );
}

/// The settings task creates the index after its answer; wait for it.
async fn assert_created(tmp: &TempDir, write: &CreatingWrite, name: &str, status: StatusCode) {
    assert!(status.is_success(), "{}: {status}", write.label);
    let meta = tmp.path().join(name).join("meta.json");
    for _ in 0..200 {
        if meta.is_file() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} did not create {name}", write.label);
}

fn held_name(index: usize) -> String {
    format!("held-{index}")
}

#[tokio::test]
async fn each_creating_write_after_delete_is_refused_until_the_hold_ends() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());

    for (index, write) in creating_writes().iter().enumerate() {
        let name = held_name(index);
        create_then_delete(&app, &name).await;

        assert_refused(&tmp, write, &name, write.send(&app, &name).await);

        state
            .manager
            .age_deleted_index_for_test(&name, Duration::from_secs(299));
        assert_refused(&tmp, write, &name, write.send(&app, &name).await);

        state
            .manager
            .age_deleted_index_for_test(&name, Duration::from_secs(2));
        let (status, body) = write.send(&app, &name).await;
        assert!(status.is_success(), "{} at 301 s: {body}", write.label);
        assert_created(&tmp, write, &name, status).await;
    }
}

#[tokio::test]
async fn with_the_hold_at_its_default_each_write_creates_at_once() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    let app = app(&tmp, state.clone());

    for (index, write) in creating_writes().iter().enumerate() {
        let name = held_name(index);
        create_then_delete(&app, &name).await;
        let (status, body) = write.send(&app, &name).await;
        assert!(status.is_success(), "{}: {body}", write.label);
        assert_created(&tmp, write, &name, status).await;
    }
}

#[tokio::test]
async fn a_name_never_deleted_is_created_by_a_write_as_today() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());

    for (index, write) in creating_writes().iter().enumerate() {
        let name = held_name(index);
        let (status, body) = write.send(&app, &name).await;
        assert!(status.is_success(), "{}: {body}", write.label);
        assert_created(&tmp, write, &name, status).await;
    }
}

#[tokio::test]
async fn multi_index_deleted_refusal_is_ambiguous_only_after_a_committed_prefix() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());
    create_then_delete(&app, "deleted").await;
    state.manager.create_tenant("live").unwrap();

    // With no earlier effect the missing-index contract remains a 404.
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/*/batch",
        serde_json::json!({"requests": [
            {"action": "addObject", "indexName": "deleted", "body": {"objectID": "b"}},
            {"action": "addObject", "indexName": "live", "body": {"objectID": "a"}}
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "Index 'deleted' does not exist");
    assert!(state.manager.get_document("live", "a").unwrap().is_none());
    assert!(!tmp.path().join("deleted").exists());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/*/batch")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"requests": [
                        {"action": "addObject", "indexName": "live", "body": {"objectID": "a"}},
                        {"action": "addObject", "indexName": "deleted", "body": {"objectID": "b"}}
                    ]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = crate::test_helpers::body_json(response).await;
    let committed = state.manager.tenant_tasks_snapshot_for_test("live");
    assert_eq!(committed.len(), 1);
    assert!(state.manager.get_document("live", "a").unwrap().is_some());
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers.get("x-flapjack-write-ambiguous").unwrap(), "true");
    assert!(headers.get("retry-after").is_none());
    assert_eq!(body["taskID"], committed[0].numeric_id);
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("Nothing of the refused group was admitted"));
    assert!(!body["message"].as_str().unwrap().contains("unknown"));
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("Index 'deleted' does not exist"),
        "{body}"
    );
    assert!(!tmp.path().join("deleted").exists());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn explicit_create_copy_move_and_import_bring_the_name_back_inside_the_hold() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());
    let write_after = |name: &'static str| {
        let app = app.clone();
        async move {
            let (status, body) = send(
                &app,
                "POST",
                &format!("/1/indexes/{name}/batch"),
                serde_json::json!({"requests": [{"action": "addObject", "body": {"objectID": "after"}}]}),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "write after {name} came back: {body}"
            );
        }
    };

    create_then_delete(&app, "created").await;
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes",
        serde_json::json!({"uid": "created"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    write_after("created").await;

    create_then_delete(&app, "copied").await;
    state.manager.create_tenant("copy-source").unwrap();
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/copy-source/operation",
        serde_json::json!({"operation": "copy", "destination": "copied"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    write_after("copied").await;

    create_then_delete(&app, "moved").await;
    state.manager.create_tenant("move-source").unwrap();
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/move-source/operation",
        serde_json::json!({"operation": "move", "destination": "moved"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The move answers with a pending task; writes are refused until it ends.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while state
            .manager
            .get_task(&body["taskID"].to_string())
            .unwrap()
            .status
            != flapjack::TaskStatus::Succeeded
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    write_after("moved").await;

    // A backup of the index taken before its DELETE is imported again.
    create_then_delete(&app, "imported").await;
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes",
        serde_json::json!({"uid": "imported"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    write_after("imported").await;
    let (status, snapshot) =
        send_raw(&app, "GET", "/1/indexes/imported/export", Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(&app, "DELETE", "/1/indexes/imported", serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send_raw(
        &app,
        "POST",
        "/1/indexes/imported/import",
        Body::from(snapshot),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    write_after("imported").await;
}

#[tokio::test]
async fn a_primary_whose_replica_was_just_deleted_still_writes_and_clears() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());
    let (status, body) = send(
        &app,
        "PUT",
        "/1/indexes/primary/settings",
        serde_json::json!({"replicas": ["primary-replica"]}),
    )
    .await;
    assert!(status.is_success(), "{body}");
    for _ in 0..200 {
        if tmp.path().join("primary-replica/meta.json").is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, body) = send(
        &app,
        "DELETE",
        "/1/indexes/primary-replica",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    state
        .manager
        .age_deleted_index_for_test("primary-replica", Duration::from_secs(10));

    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/primary/batch",
        serde_json::json!({"requests": [{"action": "addObject", "body": {"objectID": "a"}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "primary write: {body}");
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/primary/clear",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "primary clear: {body}");
}

/// A settings write that passed the handler's check while the DELETE was
/// still draining answers 200; its task then fails with the missing-index
/// error and creates nothing.
#[tokio::test]
async fn settings_accepted_while_the_delete_drains_fail_their_task_and_create_nothing() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).with_analytics().build_shared();
    state.manager.set_deleted_index_hold(HOLD);
    let app = app(&tmp, state.clone());
    let name = "draining";
    state.manager.create_tenant(name).unwrap();

    // Hold a queued write at its commit so the DELETE waits in its drain.
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let _hold = state.manager.set_before_tantivy_commit_hook_for_test(
        name,
        Arc::new({
            let release_rx = Arc::clone(&release_rx);
            move |_| {
                let _ = entered_tx.try_send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
        }),
    );
    let writer = {
        let manager = Arc::clone(&state.manager);
        tokio::spawn(async move {
            manager
                .add_documents_sync(
                    name,
                    vec![flapjack::types::Document::from_json(
                        &serde_json::json!({"objectID": "held"}),
                    )
                    .unwrap()],
                )
                .await
        })
    };
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("the write must reach its commit");
    let epoch_before_delete = state.manager.observe_index_epoch(name).unwrap();
    let delete = {
        let app = app.clone();
        tokio::spawn(async move {
            send(
                &app,
                "DELETE",
                &format!("/1/indexes/{name}"),
                serde_json::json!({}),
            )
            .await
        })
    };
    // Let the DELETE advance the index's epoch and start draining. Its fence
    // is registered before the advance (which runs on the blocking pool), so
    // a settings request sent on the fence alone can capture the old epoch;
    // its task then fails the stale-epoch guard and never reaches the
    // deleted-name check this test is about.
    let mut advanced = false;
    for _ in 0..1000 {
        if state.manager.observe_index_epoch(name).unwrap() != epoch_before_delete {
            advanced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(advanced, "the DELETE must advance the index's epoch");
    assert!(
        tmp.path().join(name).exists(),
        "the DELETE must still be draining"
    );

    let (status, body) = send(
        &app,
        "PUT",
        &format!("/1/indexes/{name}/settings"),
        serde_json::json!({"searchableAttributes": ["name"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let numeric_task_id = body["taskID"].as_i64().unwrap().to_string();

    release_tx.send(()).unwrap();
    let _ = writer.await.unwrap();
    let (status, body) = delete.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut outcome = None;
    for _ in 0..500 {
        let task = state
            .manager
            .get_task(&format!("task_{name}_{numeric_task_id}"))
            .or_else(|_| state.manager.get_task(&numeric_task_id))
            .unwrap();
        if let flapjack::types::TaskStatus::Failed(message) = &task.status {
            outcome = Some(message.clone());
            break;
        }
        assert!(
            !matches!(task.status, flapjack::types::TaskStatus::Succeeded),
            "the settings task must not succeed after the DELETE"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let message = outcome.expect("the settings task must fail");
    // A failed task records the error's own text, not the HTTP answer's.
    assert_eq!(
        message,
        flapjack::error::FlapjackError::TenantNotFound(name.to_string()).to_string()
    );
    assert!(!tmp.path().join(name).exists());
}
