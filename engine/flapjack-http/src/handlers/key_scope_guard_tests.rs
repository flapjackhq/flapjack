//! Every explicit index name is authorized before any read, mutation or replay.
use super::AppState;
use crate::auth::{generate_secured_api_key, ApiKey, KeyStore};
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

const ADMIN: &str = "move-fixture-admin";
struct Fixture {
    _root: TempDir,
    state: Arc<AppState>,
    app: Router,
    keys: Arc<KeyStore>,
}
impl Fixture {
    async fn new() -> Self {
        let f = Self::open(TempDir::new().unwrap());
        for name in ["a", "a_b"] {
            f.mutate(
                &format!("/1/indexes/{name}/settings"),
                "PUT",
                json!({"userData":{"owner":name}}),
                ADMIN,
            )
            .await;
            f.mutate(
                &format!("/1/indexes/{name}/kept"),
                "PUT",
                json!({"owner":name}),
                ADMIN,
            )
            .await;
        }
        f
    }
    fn open(root: TempDir) -> Self {
        let keys = Arc::new(KeyStore::load_or_create(root.path(), ADMIN));
        let mut state = TestStateBuilder::new(&root).with_analytics().build();
        state.key_store = Some(keys.clone());
        let state = Arc::new(state);
        let app =
            build_test_router_for_state(state.clone(), &root, Some(keys.clone()), root.path());
        Self {
            _root: root,
            state,
            app,
            keys,
        }
    }
    fn key(&self, indexes: &[&str], secured: bool) -> String {
        let allowed = if secured {
            vec!["a", "a_b"]
        } else {
            indexes.to_vec()
        };
        let key: ApiKey = serde_json::from_value(json!({
            "hash":"", "salt":"", "createdAt":0,
            "acl":["search","addObject","editSettings","settings","analytics","usage","listIndexes","logs"], "indexes":allowed
        }))
        .unwrap();
        let value = self.keys.create_key(key).1;
        if secured {
            generate_secured_api_key(&value, &format!("restrictIndices={}", indexes.join(",")))
        } else {
            value
        }
    }
    async fn call(&self, method: &str, path: &str, body: Value, key: &str) -> (StatusCode, Value) {
        self.call_with_idempotency(method, path, body, key, None)
            .await
    }
    async fn call_with_idempotency(
        &self,
        method: &str,
        path: &str,
        body: Value,
        key: &str,
        idempotency: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-algolia-application-id", "fixture")
            .header("x-algolia-api-key", key);
        if let Some(value) = idempotency {
            request = request.header(crate::idempotency::IDEMPOTENCY_HEADER, value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn wait(&self, task: i64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = self
                    .call("GET", &format!("/1/task/{task}"), Value::Null, ADMIN)
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                if body["status"] == "published" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn mutate(
        &self,
        path: &str,
        method: &str,
        body: Value,
        key: &str,
    ) -> (StatusCode, Value) {
        let (status, body) = self.call(method, path, body, key).await;
        if status.is_success() {
            if let Some(task) = body["taskID"].as_i64() {
                self.wait(task).await;
            } else if let Some(tasks) = body["taskID"].as_object() {
                for task in tasks.values() {
                    self.wait(task.as_i64().unwrap()).await;
                }
            }
        }
        (status, body)
    }
    async fn destination(&self) -> Value {
        let (status, record) = self
            .call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let (status, settings) = self
            .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "{settings}");
        json!({"record":record,"configuration":settings["userData"]})
    }
}
async fn batch_checks_all_targets(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let before = f.destination().await;
    let (status,body) = f.mutate("/1/indexes/*/batch","POST",json!({"requests":[
        {"indexName":"a","action":"addObject","body":{"objectID":"must-not-write","owner":"a"}},
        {"indexName":"a_b","action":"addObject","body":{"objectID":"kept","owner":"unauthorized"}}
    ]}),&key).await;
    let after = f.destination().await;
    let first = f
        .call("GET", "/1/indexes/a/must-not-write", Value::Null, ADMIN)
        .await
        .0;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, after, first),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            before,
            StatusCode::NOT_FOUND
        )
    );
}

#[tokio::test]
async fn destination_rights_audit_multi_index_write_checks_every_name_before_any_effect() {
    batch_checks_all_targets(false).await;
}
#[tokio::test]
async fn guard_batch_all_targets_secured() {
    batch_checks_all_targets(true).await;
}
async fn wildcard_document_fallback(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let before = f.destination().await;
    let answer = f
        .mutate(
            "/1/indexes/*/batch",
            "POST",
            json!({"objectID":"must-not-write","owner":"unscoped fallback"}),
            &key,
        )
        .await;
    let after = f.destination().await;
    let wildcard_created = f.state.manager.base_path.join("*").exists();
    f.state.manager.graceful_shutdown().await;
    assert!(
        !wildcard_created,
        "the wildcard route must not create an unscoped literal index"
    );
    assert_eq!(after, before);
    assert_eq!(
        answer,
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403})
        )
    );
}
#[tokio::test]
async fn guard_batch_fallback_parent() {
    wildcard_document_fallback(false).await;
}
#[tokio::test]
async fn guard_batch_fallback_secured() {
    wildcard_document_fallback(true).await;
}
async fn audit_batch_replay(secured: bool, change_targets: bool) {
    let f = Fixture::new().await;
    let request = json!({"requests":[{"indexName":"a_b","action":"addObject","body":{"objectID":"kept","owner":"a_b"}}]});
    let (status, accepted) = f
        .call_with_idempotency(
            "POST",
            "/1/indexes/*/batch",
            request.clone(),
            ADMIN,
            Some("cached-batch"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    for task in accepted["taskID"].as_object().unwrap().values() {
        f.wait(task.as_i64().unwrap()).await;
    }
    let before = f.destination().await;
    let key = f.key(&["a"], secured);
    // Both replayers submit the same allowed A body. Only the cached B reply
    // distinguishes the broad key from the narrow key, not body preflight.
    let replay = json!({"requests":[{"indexName":"a","action":"addObject","body":{"objectID":"must-not-write"}}]});
    if !change_targets {
        let wide = f.key(&["a", "a_b"], false);
        assert_eq!(
            f.call_with_idempotency(
                "POST",
                "/1/indexes/*/batch",
                replay.clone(),
                &wide,
                Some("cached-batch")
            )
            .await,
            (StatusCode::OK, accepted.clone())
        );
    }
    let (status, body) = f
        .call_with_idempotency(
            "POST",
            "/1/indexes/*/batch",
            replay.clone(),
            &key,
            Some("cached-batch"),
        )
        .await;
    let after = f.destination().await;
    let first = f
        .call("GET", "/1/indexes/a/must-not-write", Value::Null, ADMIN)
        .await
        .0;
    let both = f.key(&["a", "a_b"], false);
    let (wide_status, wide_body) = f
        .call_with_idempotency(
            "POST",
            "/1/indexes/*/batch",
            replay,
            &both,
            Some("cached-batch"),
        )
        .await;
    assert_eq!((wide_status, wide_body), (StatusCode::OK, accepted));
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, after, first),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            before,
            StatusCode::NOT_FOUND
        )
    );
}
#[tokio::test]
async fn guard_replay_parent() {
    audit_batch_replay(false, false).await;
}
#[tokio::test]
async fn guard_replay_secured() {
    audit_batch_replay(true, false).await;
}
#[tokio::test]
async fn guard_replay_changed_body_parent() {
    audit_batch_replay(false, true).await;
}
#[tokio::test]
async fn guard_replay_changed_body_secured() {
    audit_batch_replay(true, true).await;
}
async fn replica_link_checks_target(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let before = f.destination().await;
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"]}),
            &key,
        )
        .await;
    let after = f.destination().await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, after),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            before
        )
    );
}

#[tokio::test]
async fn destination_rights_audit_replica_link_cannot_replace_an_out_of_scope_index() {
    replica_link_checks_target(false).await;
}
#[tokio::test]
async fn guard_replica_link_target_secured() {
    replica_link_checks_target(true).await;
}
async fn bound_replicas(f: &Fixture) -> Value {
    let (status, body) = f
        .call("GET", "/1/indexes/a/settings", Value::Null, ADMIN)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}
async fn audit_replica_removal(secured: bool) {
    let f = Fixture::new().await;
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"]}),
            ADMIN,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = bound_replicas(&f).await;
    let key = f.key(&["a"], secured);
    let (status, body) = f
        .mutate("/1/indexes/a/settings", "PUT", json!({"replicas":[]}), &key)
        .await;
    let after = bound_replicas(&f).await;
    let (_, replica) = f
        .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, after, replica["primary"].clone()),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            before,
            json!("a")
        )
    );
}
#[tokio::test]
async fn guard_replica_removal_parent() {
    audit_replica_removal(false).await;
}
#[tokio::test]
async fn guard_replica_removal_secured() {
    audit_replica_removal(true).await;
}
async fn established_mirroring(secured: bool) {
    let f = Fixture::new().await;
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"]}),
            ADMIN,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let key = f.key(&["a"], secured);
    let (status, body) = f
        .mutate(
            "/1/indexes/a/new-record",
            "PUT",
            json!({"marker":"primary-only"}),
            &key,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, record) = f
        .call("GET", "/1/indexes/a_b/new-record", Value::Null, ADMIN)
        .await;
    assert_eq!(
        (status, record),
        (
            StatusCode::OK,
            json!({"objectID":"new-record","marker":"primary-only"})
        )
    );
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings?forwardToReplicas=true",
            "PUT",
            json!({"attributesForFaceting":["marker"]}),
            &key,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, replica) = f
        .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
        .await;
    assert_eq!(replica["attributesForFaceting"], json!(["marker"]));
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"],"hitsPerPage":7}),
            &key,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.state.manager.graceful_shutdown().await;
}
#[tokio::test]
async fn guard_replica_existing_mirroring_parent() {
    established_mirroring(false).await;
}
#[tokio::test]
async fn guard_replica_existing_mirroring_secured() {
    established_mirroring(true).await;
}
struct QueuedPause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl Drop for QueuedPause {
    fn drop(&mut self) {
        self.release.notify_one();
    }
}
fn pause_settings(f: &Fixture) -> QueuedPause {
    let pause = QueuedPause {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let entered = pause.entered.clone();
    let release = pause.release.clone();
    f.state
        .manager
        .enqueue_index_operation("a", async move {
            entered.notify_one();
            release.notified().await;
            Ok(())
        })
        .unwrap();
    pause
}
async fn audit_replica_queued_relink(secured: bool) {
    let f = Fixture::new().await;
    let (status, body) = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"]}),
            ADMIN,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = pause_settings(&f);
    tokio::time::timeout(Duration::from_secs(10), first.entered.notified())
        .await
        .unwrap();
    let (status, remove) = f
        .call(
            "PUT",
            "/1/indexes/a/settings",
            json!({"replicas":[]}),
            ADMIN,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{remove}");
    let second = pause_settings(&f);
    let key = f.key(&["a"], secured);
    // At admission this list is unchanged; the earlier authorized removal has
    // not run yet. Its destination becomes independent before this task runs.
    let (status, keep) = f
        .call(
            "PUT",
            "/1/indexes/a/settings",
            json!({"replicas":["a_b"],"hitsPerPage":7}),
            &key,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{keep}");
    first.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), second.entered.notified())
        .await
        .unwrap();
    f.wait(remove["taskID"].as_i64().unwrap()).await;
    let (status, before) = f
        .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
        .await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert!(
        before["primary"].is_null(),
        "the first task removed the binding: {before}"
    );
    let source_before = bound_replicas(&f).await;
    assert_eq!(source_before["hitsPerPage"], 20);
    second.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let answer = f
                .call(
                    "GET",
                    &format!("/1/task/{}", keep["taskID"]),
                    Value::Null,
                    ADMIN,
                )
                .await;
            if answer.0 != StatusCode::OK || answer.1["status"] != "notPublished" {
                break answer;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let (_, after) = f
        .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
        .await;
    let source_after = bound_replicas(&f).await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        source_after, source_before,
        "the whole settings mutation must be refused"
    );
    assert_eq!(
        after, before,
        "a task admitted as unchanged must not relink a now-independent forbidden index"
    );
    assert_eq!(
        result,
        (
            StatusCode::BAD_REQUEST,
            json!({"message":"The task failed.","status":400,"code":"task_failed"})
        )
    );
}
#[tokio::test]
async fn guard_replica_queued_relink_parent() {
    audit_replica_queued_relink(false).await;
}
#[tokio::test]
async fn guard_replica_queued_relink_secured() {
    audit_replica_queued_relink(true).await;
}

/// Cancel a queued, durably accepted settings task, then use the real startup
/// barrier. Its authority must survive without the original request/key object.
fn replica_queued_scope_survives_restart(secured: bool, remove_admitted_set: bool) {
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let (root, task, source_before, replica_before, held_pause) = first.block_on(async {
        let f = Fixture::new().await;
        let (status, body) = f
            .mutate(
                "/1/indexes/a/settings",
                "PUT",
                json!({"replicas":["a_b"]}),
                ADMIN,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let first = pause_settings(&f);
        tokio::time::timeout(Duration::from_secs(10), first.entered.notified())
            .await
            .unwrap();
        let (status, remove) = f
            .call(
                "PUT",
                "/1/indexes/a/settings",
                json!({"replicas":[]}),
                ADMIN,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{remove}");
        let second = pause_settings(&f);
        let key = f.key(
            if remove_admitted_set {
                &["a", "a_b"]
            } else {
                &["a"]
            },
            secured,
        );
        let (status, keep) = f
            .call(
                "PUT",
                "/1/indexes/a/settings",
                json!({"replicas":["a_b"],"hitsPerPage":7}),
                &key,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{keep}");
        first.release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), second.entered.notified())
            .await
            .unwrap();
        f.wait(remove["taskID"].as_i64().unwrap()).await;
        let source_before = bound_replicas(&f).await;
        let (status, replica_before) = f
            .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "{replica_before}");
        assert!(replica_before["primary"].is_null());
        assert_eq!(source_before["hitsPerPage"], 20);
        let task = keep["taskID"].as_i64().unwrap();
        let path = f
            ._root
            .path()
            .join(".settings_tasks")
            .join(format!("{task}.json"));
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if remove_admitted_set {
            record["intent"]
                .as_object_mut()
                .unwrap()
                .remove("replica_authorized_names");
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        // Keep the second queue barrier closed until the runtime is stopped.
        // Drop normally resumes it, which would race the process-loss boundary.
        let root = f._root;
        (root, task, source_before, replica_before, second)
    });
    // The barrier is held in the returned value until cancellation has ended.
    first.shutdown_timeout(Duration::from_secs(1));
    drop(held_pause);
    let second = runtime();
    second.block_on(async {
        let f = Fixture::open(root);
        crate::server::run_pre_serve_barrier(&f.state)
            .await
            .unwrap();
        let source_after = bound_replicas(&f).await;
        let (_, replica_after) = f
            .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
            .await;
        let answer = f
            .call("GET", &format!("/1/task/{task}"), Value::Null, ADMIN)
            .await;
        f.state.manager.graceful_shutdown().await;
        assert_eq!(
            source_after, source_before,
            "replay must not apply any settings"
        );
        assert_eq!(
            replica_after, replica_before,
            "replay must not relink a forbidden standalone index"
        );
        assert_eq!(
            answer,
            (
                StatusCode::BAD_REQUEST,
                json!({"message":"The task failed.","status":400,"code":"task_failed"})
            )
        );
    });
    second.shutdown_timeout(Duration::from_secs(1));
}
#[test]
fn guard_replica_restart_parent() {
    replica_queued_scope_survives_restart(false, false);
}
#[test]
fn guard_replica_restart_secured() {
    replica_queued_scope_survives_restart(true, false);
}
#[test]
fn guard_replica_missing_admitted_set_restart() {
    replica_queued_scope_survives_restart(false, true);
}
async fn audit_suggestions(destination: &str, source: &str, secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    assert_eq!(
        f.call("GET", "/1/indexes/a/kept", Value::Null, &key)
            .await
            .0,
        StatusCode::OK
    );
    let before = f
        .call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
        .await;
    let (status, body) = f
        .call(
            "POST",
            "/1/configs",
            json!({"indexName":destination,"sourceIndices":[{"indexName":source}]}),
            &key,
        )
        .await;
    let store = flapjack::query_suggestions::QsConfigStore::new(&f.state.manager.base_path);
    if status.is_success() {
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.load_status(destination).is_running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    let created = store.config_exists(destination);
    let after = f
        .call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, created, after),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            false,
            before
        )
    );
}
#[tokio::test]
async fn destination_rights_audit_suggestions_destination_parent() {
    audit_suggestions("a_b", "a", false).await;
}
#[tokio::test]
async fn destination_rights_audit_suggestions_destination_secured() {
    audit_suggestions("a_b", "a", true).await;
}
#[tokio::test]
async fn destination_rights_audit_suggestions_source_parent() {
    audit_suggestions("a", "a_b", false).await;
}
#[tokio::test]
async fn destination_rights_audit_suggestions_source_secured() {
    audit_suggestions("a", "a_b", true).await;
}

async fn config_update_new_source(secured: bool) {
    let f = Fixture::new().await;
    let store = flapjack::query_suggestions::QsConfigStore::new(&f.state.manager.base_path);
    let before: flapjack::query_suggestions::QsConfig =
        serde_json::from_value(json!({"indexName":"a", "sourceIndices":[]})).unwrap();
    store.save_config(&before).unwrap();
    let key = f.key(&["a"], secured);
    let answer = f
        .call(
            "PUT",
            "/1/configs/a",
            json!({"indexName":"a", "sourceIndices":[{"indexName":"a_b"}]}),
            &key,
        )
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while store.load_status("a").is_running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let after = store.load_config("a").unwrap().unwrap();
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        answer,
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key", "status":403})
        )
    );
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
}
#[tokio::test]
async fn guard_config_new_source_parent() {
    config_update_new_source(false).await;
}
#[tokio::test]
async fn guard_config_new_source_secured() {
    config_update_new_source(true).await;
}
async fn audit_existing_config(
    method: &str,
    path: &str,
    destination: &str,
    source: &str,
    secured: bool,
) {
    let f = Fixture::new().await;
    let config: flapjack::query_suggestions::QsConfig = serde_json::from_value(
        json!({"indexName":destination,"sourceIndices":[{"indexName":source}]}),
    )
    .unwrap();
    let store = flapjack::query_suggestions::QsConfigStore::new(&f.state.manager.base_path);
    store.save_config(&config).unwrap();
    let before = serde_json::to_value(store.load_config(destination).unwrap()).unwrap();
    let key = f.key(&["a"], secured);
    let (status, body) = f
        .call(method, path, serde_json::to_value(&config).unwrap(), &key)
        .await;
    if store.load_status(destination).is_running {
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.load_status(destination).is_running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    let after = serde_json::to_value(store.load_config(destination).unwrap()).unwrap();
    f.state.manager.graceful_shutdown().await;
    if path == "/1/configs" {
        assert_eq!((status, body, after), (StatusCode::OK, json!([]), before));
    } else {
        assert_eq!(
            (status, body, after),
            (
                StatusCode::FORBIDDEN,
                json!({"message":"Invalid Application-ID or API key","status":403}),
                before
            ),
            "{method} {path}"
        );
    }
}
macro_rules! config_routes {
    ($($parent:ident,$secured:ident=>$method:literal,$path:literal,$dest:literal,$source:literal;)*)=>{$(
        #[tokio::test] async fn $parent() {audit_existing_config($method,$path,$dest,$source,false).await;}
        #[tokio::test] async fn $secured() {audit_existing_config($method,$path,$dest,$source,true).await;}
    )*};
}
config_routes! {
    guard_config_get_dest_parent,guard_config_get_dest_secured=>"GET","/1/configs/a_b","a_b","a";
    guard_config_get_source_parent,guard_config_get_source_secured=>"GET","/1/configs/a","a","a_b";
    guard_config_update_dest_parent,guard_config_update_dest_secured=>"PUT","/1/configs/a_b","a_b","a";
    guard_config_update_source_parent,guard_config_update_source_secured=>"PUT","/1/configs/a","a","a_b";
    guard_config_delete_parent,guard_config_delete_secured=>"DELETE","/1/configs/a_b","a_b","a";
    guard_config_build_parent,guard_config_build_secured=>"POST","/1/configs/a/build","a","a_b";
    guard_config_status_parent,guard_config_status_secured=>"GET","/1/configs/a_b/status","a_b","a";
    guard_config_logs_parent,guard_config_logs_secured=>"GET","/1/logs/a_b","a_b","a";
    guard_config_list_parent,guard_config_list_secured=>"GET","/1/configs","a_b","a";
    guard_config_stored_source_delete_parent,guard_config_stored_source_delete_secured=>"DELETE","/1/configs/a","a","a_b";
    guard_config_stored_source_status_parent,guard_config_stored_source_status_secured=>"GET","/1/configs/a/status","a","a_b";
    guard_config_stored_source_logs_parent,guard_config_stored_source_logs_secured=>"GET","/1/logs/a","a","a_b";
    guard_config_stored_source_list_parent,guard_config_stored_source_list_secured=>"GET","/1/configs","a","a_b";
}
async fn config_round_trip(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a", "a_b"], secured);
    let config = json!({"indexName":"a_b","sourceIndices":[{"indexName":"a"}]});
    let store = flapjack::query_suggestions::QsConfigStore::new(&f.state.manager.base_path);
    let wait_build = || async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.load_status("a_b").is_running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    };
    let (status, body) = f.call("POST", "/1/configs", config.clone(), &key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_build().await;
    for path in ["/1/configs/a_b", "/1/configs/a_b/status", "/1/logs/a_b"] {
        let (status, body) = f.call("GET", path, Value::Null, &key).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let (status, listed) = f.call("GET", "/1/configs", Value::Null, &key).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let (status, body) = f.call("PUT", "/1/configs/a_b", config, &key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_build().await;
    let (status, body) = f
        .call("POST", "/1/configs/a_b/build", json!({}), &key)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_build().await;
    let (status, body) = f.call("DELETE", "/1/configs/a_b", Value::Null, &key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!store.config_exists("a_b"));
    f.state.manager.graceful_shutdown().await;
}
#[tokio::test]
async fn guard_config_allowed_parent() {
    config_round_trip(false).await;
}
#[tokio::test]
async fn guard_config_allowed_secured() {
    config_round_trip(true).await;
}
async fn audit_named_read(path: &str, secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let allowed = path.replace("index=a_b", "index=a").replace("/a_b", "/a");
    assert_eq!(
        f.call("GET", &allowed, Value::Null, &key).await.0,
        StatusCode::OK,
        "valid key on own index: {allowed}"
    );
    let (status, body) = f.call("GET", path, Value::Null, &key).await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403})
        ),
        "{path}"
    );
}
macro_rules! audit_named_reads {
    ($($parent:ident, $secured:ident => $path:literal;)*) => {$(
        #[tokio::test] async fn $parent() { audit_named_read($path, false).await; }
        #[tokio::test] async fn $secured() { audit_named_read($path, true).await; }
    )*};
}
audit_named_reads! {
    destination_rights_audit_new_usage_parent, destination_rights_audit_new_usage_secured => "/1/usage/records/a_b";
}
async fn audit_catalog_create(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let (status, body) = f
        .call("POST", "/1/indexes", json!({"uid":"a_b_new"}), &key)
        .await;
    let exists = f.state.manager.base_path.join("a_b_new").exists();
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body, exists),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            false
        )
    );
}
#[tokio::test]
async fn destination_rights_audit_new_create_parent() {
    audit_catalog_create(false).await;
}
#[tokio::test]
async fn destination_rights_audit_new_create_secured() {
    audit_catalog_create(true).await;
}
async fn audit_catalog_list(secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    let (status, body) = f.call("GET", "/1/indexes", Value::Null, &key).await;
    let names = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].clone())
        .collect::<Vec<_>>();
    f.state.manager.graceful_shutdown().await;
    assert_eq!((status, names), (StatusCode::OK, vec![json!("a")]));
}
#[tokio::test]
async fn destination_rights_audit_new_list_parent() {
    audit_catalog_list(false).await;
}
#[tokio::test]
async fn destination_rights_audit_new_list_secured() {
    audit_catalog_list(true).await;
}
async fn audit_global_usage(secured: bool) {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("GET", "/1/usage/records", Value::Null, ADMIN)
            .await
            .0,
        StatusCode::OK
    );
    let key = f.key(&["a"], secured);
    let (status, body) = f.call("GET", "/1/usage/records", Value::Null, &key).await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (status, body),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403})
        )
    );
}
#[tokio::test]
async fn guard_global_usage_parent() {
    audit_global_usage(false).await;
}
#[tokio::test]
async fn guard_global_usage_secured() {
    audit_global_usage(true).await;
}

audit_named_reads! {
    destination_rights_audit_new_devices_parent, destination_rights_audit_new_devices_secured => "/2/devices?index=a_b";
    destination_rights_audit_new_geo_parent, destination_rights_audit_new_geo_secured => "/2/geo?index=a_b";
    destination_rights_audit_new_geo_country_parent, destination_rights_audit_new_geo_country_secured => "/2/geo/US?index=a_b";
    destination_rights_audit_new_geo_regions_parent, destination_rights_audit_new_geo_regions_secured => "/2/geo/US/regions?index=a_b";
    destination_rights_audit_new_revenue_parent, destination_rights_audit_new_revenue_secured => "/2/conversions/revenue?index=a_b";
    destination_rights_audit_new_countries_parent, destination_rights_audit_new_countries_secured => "/2/countries?index=a_b";
    destination_rights_audit_new_status_parent, destination_rights_audit_new_status_secured => "/2/status?index=a_b";
}

fn marker_key(f: &Fixture, indexes: &[&str]) -> String {
    let key: ApiKey = serde_json::from_value(json!({
        "hash":"", "salt":"", "createdAt":0,
        "acl":["search","browse","addObject","editSettings","settings","recommendation"],"indexes":indexes
    }))
    .unwrap();
    f.keys.create_key(key).1
}

async fn guard_marker_name(name: &str, secured: bool) {
    let f = Fixture::new().await;
    f.mutate(
        &format!("/1/indexes/{name}/kept"),
        "PUT",
        json!({"owner":"fixture"}),
        ADMIN,
    )
    .await;
    let unrestricted = marker_key(&f, &[]);
    let key = if secured {
        generate_secured_api_key(&marker_key(&f, &[]), "restrictIndices=a")
    } else {
        marker_key(&f, &["a"])
    };
    let routes = [
        ("POST", "query", json!({"query":""})),
        ("GET", "kept", Value::Null),
        ("POST", "browse", json!({})),
        ("GET", "settings", Value::Null),
        ("PUT", "kept", json!({"owner":"fixture"})),
    ];
    // Both kinds of admitted key have every necessary ACL. A normal broad key
    // can still use these literal names; they are not reserved by this change.
    for (method, suffix, body) in &routes {
        let allowed = f
            .mutate(
                &format!("/1/indexes/{name}/{suffix}"),
                method,
                body.clone(),
                &unrestricted,
            )
            .await;
        assert_eq!(
            allowed.0,
            StatusCode::OK,
            "{method} {name}/{suffix}: {:?}",
            allowed.1
        );
        let own = f
            .mutate(
                &format!("/1/indexes/a/{suffix}"),
                method,
                body.clone(),
                &key,
            )
            .await;
        assert_eq!(
            own.0,
            StatusCode::OK,
            "valid own-index ACL: {method}/{suffix}: {:?}",
            own.1
        );
    }
    let mut answers = Vec::new();
    for (method, suffix, body) in routes {
        let body = if method == "PUT" {
            json!({"owner":"denied"})
        } else {
            body
        };
        answers.push(
            f.mutate(&format!("/1/indexes/{name}/{suffix}"), method, body, &key)
                .await,
        );
    }
    let (_, after) = f
        .call(
            "GET",
            &format!("/1/indexes/{name}/kept"),
            Value::Null,
            ADMIN,
        )
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (answers, after["owner"].clone()),
        (
            vec![
                (
                    StatusCode::FORBIDDEN,
                    json!({"message":"Invalid Application-ID or API key","status":403})
                );
                5
            ],
            json!("fixture")
        ),
        "literal {name}"
    );
}
macro_rules! marker_names {
    ($($parent:ident,$secured:ident=>$name:literal;)*) => {$(
        #[tokio::test] async fn $parent() {guard_marker_name($name,false).await;}
        #[tokio::test] async fn $secured() {guard_marker_name($name,true).await;}
    )*};
}
marker_names! {
    guard_marker_queries_parent,guard_marker_queries_secured=>"queries";
    guard_marker_objects_parent,guard_marker_objects_secured=>"objects";
    guard_marker_star_parent,guard_marker_star_secured=>"*";
}

async fn guard_multi_route(suffix: &str, secured: bool) {
    let f = Fixture::new().await;
    let key = if secured {
        generate_secured_api_key(&marker_key(&f, &[]), "restrictIndices=a")
    } else {
        marker_key(&f, &["a"])
    };
    let operation = |index: &str, id: &str| match suffix {
        "batch" => json!({"indexName":index,"action":"addObject","body":{"objectID":id}}),
        "queries" => json!({"indexName":index,"params":"query="}),
        "objects" => json!({"indexName":index,"objectID":"kept"}),
        "recommendations" => {
            json!({"indexName":index,"model":"trending-items","threshold":0,"analytics":false})
        }
        _ => unreachable!(),
    };
    let path = format!("/1/indexes/*/{suffix}");
    let allowed = f
        .mutate(
            &path,
            "POST",
            json!({"requests":[operation("a","multi-allowed")]}),
            &key,
        )
        .await;
    assert_eq!(allowed.0, StatusCode::OK, "{path}: {:?}", allowed.1);
    let before = f.destination().await;
    let answer = f
        .mutate(
            &path,
            "POST",
            json!({"requests":[operation("a","multi-denied"),operation("a_b","multi-denied")]}),
            &key,
        )
        .await;
    let after = f.destination().await;
    let prefix = f
        .call("GET", "/1/indexes/a/multi-denied", Value::Null, ADMIN)
        .await
        .0;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        (answer, after, prefix),
        (
            (
                StatusCode::FORBIDDEN,
                json!({"message":"Invalid Application-ID or API key","status":403})
            ),
            before,
            StatusCode::NOT_FOUND
        ),
        "{path}"
    );
}
macro_rules! multi_routes {
    ($($parent:ident,$secured:ident=>$suffix:literal;)*) => {$(
        #[tokio::test] async fn $parent() {guard_multi_route($suffix,false).await;}
        #[tokio::test] async fn $secured() {guard_multi_route($suffix,true).await;}
    )*};
}
multi_routes! {
    guard_multi_batch_parent,guard_multi_batch_secured=>"batch";
    guard_multi_queries_parent,guard_multi_queries_secured=>"queries";
    guard_multi_objects_parent,guard_multi_objects_secured=>"objects";
    guard_multi_recommendations_parent,guard_multi_recommendations_secured=>"recommendations";
}

// Review regressions: exercise the real routes and observe both records and settings.
fn review_key(f: &Fixture, indexes: &[&str], secured: bool) -> String {
    let parent: ApiKey = serde_json::from_value(json!({
        "hash":"", "salt":"", "createdAt":0,
        "acl":["search","browse","addObject","editSettings","settings","analytics","usage","listIndexes","logs"],
        "indexes": if secured { Vec::<&str>::new() } else { indexes.to_vec() }
    })).unwrap();
    let parent = f.keys.create_key(parent).1;
    if secured {
        generate_secured_api_key(&parent, &format!("restrictIndices={}", indexes.join(",")))
    } else {
        parent
    }
}
async fn review_full_wildcard(secured: bool) {
    let f = Fixture::new().await;
    let key = review_key(&f, &["*"], secured);
    for path in ["/1/usage/records", "/2/overview"] {
        let (status, body) = f.call("GET", path, Value::Null, &key).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let limited = generate_secured_api_key(&f.key(&["a"], false), "restrictIndices=*");
    assert_eq!(
        f.call("GET", "/1/usage/records", Value::Null, &limited)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    f.state.manager.graceful_shutdown().await;
}
#[tokio::test]
async fn review_full_wildcard_parent() {
    review_full_wildcard(false).await;
}
#[tokio::test]
async fn review_full_wildcard_secured() {
    review_full_wildcard(true).await;
}
async fn review_literal_star_replay(secured: bool) {
    let f = Fixture::new().await;
    f.mutate("/1/indexes/*/kept", "PUT", json!({"kept":true}), ADMIN)
        .await;
    let key = review_key(&f, &["*"], secured);
    let body = json!({"objectID":"one", "value":1});
    let first = f
        .call_with_idempotency(
            "POST",
            "/1/indexes/*/batch",
            body.clone(),
            &key,
            Some("literal-star"),
        )
        .await;
    assert_eq!(first.0, StatusCode::OK, "{:?}", first);
    f.wait(first.1["taskID"].as_i64().unwrap()).await;
    let second = f
        .call_with_idempotency(
            "POST",
            "/1/indexes/*/batch",
            body,
            &key,
            Some("literal-star"),
        )
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(second, first);
}
#[tokio::test]
async fn review_literal_star_replay_parent() {
    review_literal_star_replay(false).await;
}
#[tokio::test]
async fn review_literal_star_replay_secured() {
    review_literal_star_replay(true).await;
}
#[tokio::test]
async fn review_unreadable_cache_never_reexecutes() {
    let f = Fixture::new().await;
    for (i, bytes) in ["not-json", r#"{"taskID":[],"objectIDs":[]}"#]
        .into_iter()
        .enumerate()
    {
        for indexes in [&["*"][..], &["a"][..]] {
            let key = review_key(&f, indexes, false);
            let nonce = format!("bad-{i}-{}", indexes[0]);
            f.state
                .idempotency_cache
                .store_scoped(
                    "fixture",
                    "*",
                    &nonce,
                    crate::idempotency::IdempotencyRecord::json(
                        StatusCode::OK,
                        bytes.to_owned().into(),
                    ),
                )
                .unwrap();
            let body = json!({"requests":[{"indexName":"a","action":"addObject","body":{"objectID":"must-not-write"}}]});
            let (status, response) = f
                .call_with_idempotency("POST", "/1/indexes/*/batch", body, &key, Some(&nonce))
                .await;
            assert_eq!(status, StatusCode::CONFLICT, "{response}");
            assert_eq!(
                f.call("GET", "/1/indexes/a/must-not-write", Value::Null, ADMIN)
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                f.state
                    .idempotency_cache
                    .lookup_scoped("fixture", "*", &nonce)
                    .unwrap()
                    .unwrap()
                    .body
                    .as_ref(),
                bytes.as_bytes()
            );
        }
    }
    f.state.manager.graceful_shutdown().await;
}
async fn review_copy_links(
    secured: bool,
    operation: &str,
    primary_pointer: bool,
    remove_link: bool,
) {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/dest/kept",
        "PUT",
        json!({"owner":"dest"}),
        ADMIN,
    )
    .await;
    let owner = if remove_link { "dest" } else { "a" };
    let linked = f
        .mutate(
            &format!("/1/indexes/{owner}/settings"),
            "PUT",
            json!({"replicas":["a_b"]}),
            ADMIN,
        )
        .await;
    assert_eq!(linked.0, StatusCode::OK, "{:?}", linked);
    let source = if primary_pointer { "a_b" } else { "a" };
    let key = review_key(&f, &[source, "dest"], secured);
    let mut snapshots = Vec::new();
    for name in ["a", "a_b", "dest"] {
        snapshots.push(
            f.call(
                "GET",
                &format!("/1/indexes/{name}/settings"),
                Value::Null,
                ADMIN,
            )
            .await,
        );
        snapshots.push(
            f.call(
                "GET",
                &format!("/1/indexes/{name}/kept"),
                Value::Null,
                ADMIN,
            )
            .await,
        );
    }
    let mut request = json!({"operation":if operation == "settings" {"copy"} else {operation},"destination":"dest"});
    if operation == "settings" {
        request["scope"] = json!(["settings"]);
    }
    let result = f
        .mutate(
            &format!("/1/indexes/{source}/operation"),
            "POST",
            request,
            &key,
        )
        .await;
    let mut after = Vec::new();
    for name in ["a", "a_b", "dest"] {
        after.push(
            f.call(
                "GET",
                &format!("/1/indexes/{name}/settings"),
                Value::Null,
                ADMIN,
            )
            .await,
        );
        after.push(
            f.call(
                "GET",
                &format!("/1/indexes/{name}/kept"),
                Value::Null,
                ADMIN,
            )
            .await,
        );
    }
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        result,
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403})
        )
    );
    assert_eq!(after, snapshots);
}
macro_rules! review_copy_case {
    ($name:ident, $secured:expr, $operation:expr, $primary:expr, $remove:expr) => {
        #[tokio::test]
        async fn $name() {
            review_copy_links($secured, $operation, $primary, $remove).await;
        }
    };
}
review_copy_case!(review_copy_replicas_parent, false, "copy", false, false);
review_copy_case!(review_copy_replicas_secured, true, "copy", false, false);
review_copy_case!(
    review_scoped_replicas_parent,
    false,
    "settings",
    false,
    false
);
review_copy_case!(
    review_scoped_replicas_secured,
    true,
    "settings",
    false,
    false
);
review_copy_case!(review_move_replicas_parent, false, "move", false, false);
review_copy_case!(review_move_replicas_secured, true, "move", false, false);
review_copy_case!(review_copy_primary_parent, false, "copy", true, false);
review_copy_case!(review_copy_primary_secured, true, "copy", true, false);
review_copy_case!(review_scoped_primary_parent, false, "settings", true, false);
review_copy_case!(review_scoped_primary_secured, true, "settings", true, false);
review_copy_case!(review_move_primary_parent, false, "move", true, false);
review_copy_case!(review_move_primary_secured, true, "move", true, false);
review_copy_case!(review_copy_remove_parent, false, "copy", false, true);
review_copy_case!(review_copy_remove_secured, true, "copy", false, true);
review_copy_case!(review_scoped_remove_parent, false, "settings", false, true);
review_copy_case!(review_scoped_remove_secured, true, "settings", false, true);
review_copy_case!(review_move_remove_parent, false, "move", false, true);
review_copy_case!(review_move_remove_secured, true, "move", false, true);

#[tokio::test]
async fn review_copy_checks_actual_settings_before_publication() {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/dest/kept",
        "PUT",
        json!({"owner":"dest"}),
        ADMIN,
    )
    .await;
    // An empty finite set represents admission before another request linked B.
    let scope: Vec<String> = Vec::new();
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    for selected in [None, Some(vec!["settings".to_owned()])] {
        let error = f
            .state
            .manager
            .copy_index_from_request("a", "dest", selected.as_deref(), Some(&scope))
            .await
            .unwrap_err();
        assert_eq!(error.status_code(), StatusCode::FORBIDDEN);
        assert_eq!(
            f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
                .await
                .1["owner"],
            "dest"
        );
        assert!(f
            .state
            .manager
            .get_settings("dest")
            .unwrap()
            .replicas
            .as_ref()
            .is_none_or(Vec::is_empty));
    }
    let result = f
        .state
        .manager
        .copy_index_requiring_source_held("a", "dest", Some(&scope))
        .await;
    assert!(matches!(result, Err(flapjack::FlapjackError::Forbidden(_))));
    let task = f
        .state
        .manager
        .copy_index_from_request(
            "a",
            "dest",
            Some(&["settings".into()]),
            Some(&["a_b".into()]),
        )
        .await
        .unwrap();
    f.wait(task.numeric_id).await;
    assert_eq!(
        f.state
            .manager
            .get_settings("dest")
            .unwrap()
            .replicas
            .as_ref()
            .unwrap(),
        &vec!["a_b".to_owned()]
    );
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "dest"
    );
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn review_move_replay_without_link_scope_refuses_new_links() {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/dest/kept",
        "PUT",
        json!({"owner":"dest"}),
        ADMIN,
    )
    .await;
    let accepted = f
        .state
        .manager
        .accept_pending_move("a", "dest", false, Some("scope-replay"), Some(&[]))
        .unwrap();
    let id = accepted.task_id;
    drop(accepted);
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    let path = f
        .state
        .manager
        .base_path
        .join(".settings_tasks")
        .join(format!("{id}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["intent"]
        .as_object_mut()
        .unwrap()
        .remove("linkAuthorizedNames");
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    f.state.manager.graceful_shutdown().await;
    let Fixture {
        _root,
        app,
        state,
        keys,
    } = f;
    drop(app);
    drop(state);
    drop(keys);
    let f = Fixture::open(_root);
    let replay: flapjack::index::manager::settings_tasks::SettingsTaskRecord =
        serde_json::from_value(record).unwrap();
    super::indices::run_pending_move(&f.state, replay, None)
        .await
        .unwrap();
    let (status, failed) = f
        .call("GET", &format!("/1/task/{id}"), Value::Null, ADMIN)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["code"], "move_failed");
    assert!(!failed.to_string().contains("a_b"));
    assert_eq!(
        f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a"
    );
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "dest"
    );
    assert!(f
        .state
        .manager
        .get_settings("dest")
        .unwrap()
        .replicas
        .as_ref()
        .is_none_or(Vec::is_empty));
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn review_linked_move_replay_authorizes_receipt_and_preserves_original_task() {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    let request = json!({"operation":"move","destination":"dest","requestId":"linked-move"});
    let wide = review_key(&f, &["a", "a_b", "dest"], false);
    let first = f
        .mutate("/1/indexes/a/operation", "POST", request.clone(), &wide)
        .await;
    assert_eq!(first.0, StatusCode::OK, "{:?}", first);
    // Also close the race where another request inserts the receipt after
    // this caller's initial lookup but before its acceptance mutex is held.
    let atomic_repeat =
        f.state
            .manager
            .accept_pending_move("a", "dest", false, Some("linked-move"), Some(&[]));
    assert!(matches!(
        atomic_repeat,
        Err(flapjack::FlapjackError::Forbidden(_))
    ));
    let narrow = review_key(&f, &["a", "dest"], false);
    assert_eq!(
        f.call("POST", "/1/indexes/a/operation", request.clone(), &narrow)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let repeat = f
        .call("POST", "/1/indexes/a/operation", request, &wide)
        .await;
    assert_eq!(repeat.0, StatusCode::OK, "{:?}", repeat);
    assert_eq!(repeat.1["taskID"], first.1["taskID"]);
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a"
    );
    f.state.manager.graceful_shutdown().await;
}

async fn r2_invalid_operation_name(source: bool, secured: bool) {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/prod_source/kept",
        "PUT",
        json!({"owner":"source"}),
        ADMIN,
    )
    .await;
    std::fs::create_dir(f.state.manager.base_path.join("prod_x")).unwrap();
    let outside = TempDir::new_in(f.state.manager.base_path.parent().unwrap()).unwrap();
    std::fs::write(
        outside.path().join("settings.json"),
        br#""outside-private-probe""#,
    )
    .unwrap();
    let bad = format!(
        "prod_x/../../{}",
        outside.path().file_name().unwrap().to_str().unwrap()
    );
    let encoded: String = url::form_urlencoded::byte_serialize(bad.as_bytes()).collect();
    let key = review_key(&f, &["prod_*"], secured);
    let path = format!(
        "/1/indexes/{}/operation",
        if source {
            encoded.as_str()
        } else {
            "prod_source"
        }
    );
    let body =
        json!({"operation":"copy","destination":if source {"prod_dest"} else {bad.as_str()}});
    let (status, response) = f.call("POST", &path, body, &key).await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert!(
        response["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("index name"),
        "{response}"
    );
    assert!(
        !response.to_string().contains("outside-private-probe"),
        "{response}"
    );
    assert!(response.get("taskID").is_none());
}
#[tokio::test]
async fn r2_bad_source_glob_parent() {
    r2_invalid_operation_name(true, false).await;
}
#[tokio::test]
async fn r2_bad_source_glob_secured() {
    r2_invalid_operation_name(true, true).await;
}
#[tokio::test]
async fn r2_bad_destination_glob_parent() {
    r2_invalid_operation_name(false, false).await;
}
#[tokio::test]
async fn r2_bad_destination_glob_secured() {
    r2_invalid_operation_name(false, true).await;
}

async fn r2_cheap_refusal(request: Value, expected: &str) {
    let f = Fixture::new().await;
    std::fs::write(
        f.state.manager.base_path.join("a/settings.json"),
        br#""private-parser-probe""#,
    )
    .unwrap();
    let key = review_key(&f, &["a", "a_b"], false);
    let (status, body) = f
        .call("POST", "/1/indexes/a/operation", request, &key)
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], expected);
    assert!(body.get("taskID").is_none());
}
#[tokio::test]
async fn r2_unknown_operation_before_read() {
    r2_cheap_refusal(
        json!({"operation":"unknown","destination":"a_b"}),
        "Unknown operation: unknown",
    )
    .await;
}
#[tokio::test]
async fn r2_require_source_misuse_before_read() {
    r2_cheap_refusal(
        json!({"operation":"copy","destination":"a_b","scope":["settings"],"requireSource":true}),
        "requireSource is only supported for unscoped copy or move",
    )
    .await;
}
#[tokio::test]
async fn r2_copy_request_id_before_read() {
    r2_cheap_refusal(
        json!({"operation":"copy","destination":"a_b","requestId":"receipt"}),
        "requestId is only supported for an ordinary move",
    )
    .await;
}
#[tokio::test]
async fn r2_empty_move_request_id_before_read() {
    r2_cheap_refusal(
        json!({"operation":"move","destination":"a_b","requestId":""}),
        "requestId must be 1 to 512 bytes",
    )
    .await;
}
#[tokio::test]
async fn r2_long_move_request_id_before_read() {
    r2_cheap_refusal(
        json!({"operation":"move","destination":"a_b","requestId":"x".repeat(513)}),
        "requestId must be 1 to 512 bytes",
    )
    .await;
}

async fn r2_restricted_unloadable_settings(destination: bool, unreadable: bool) {
    let f = Fixture::new().await;
    let name = if destination { "a_b" } else { "a" };
    let path = f.state.manager.base_path.join(name).join("settings.json");
    let saved = std::fs::read(&path).unwrap();
    if unreadable {
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("settings.json", &path).unwrap();
    } else {
        std::fs::write(&path, br#""private-parser-probe""#).unwrap();
    }
    let key = review_key(&f, &["a", "a_b"], false);
    let response = f
        .call(
            "POST",
            "/1/indexes/a/operation",
            json!({"operation":"copy","destination":"a_b"}),
            &key,
        )
        .await;
    if unreadable {
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::write(path, saved).unwrap();
    let source = f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN).await;
    let dest = f
        .call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
        .await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        response,
        (
            StatusCode::BAD_REQUEST,
            json!({"message":"Index settings could not be read","status":400})
        )
    );
    assert_eq!(source.1["owner"], "a");
    assert_eq!(dest.1["owner"], "a_b");
}
#[tokio::test]
async fn r2_source_parser_error_is_safe() {
    r2_restricted_unloadable_settings(false, false).await;
}
#[tokio::test]
async fn r2_destination_parser_error_is_safe() {
    r2_restricted_unloadable_settings(true, false).await;
}
#[cfg(unix)]
#[tokio::test]
async fn r2_source_read_error_is_safe() {
    r2_restricted_unloadable_settings(false, true).await;
}
#[cfg(unix)]
#[tokio::test]
async fn r2_destination_read_error_is_safe() {
    r2_restricted_unloadable_settings(true, true).await;
}

async fn r2_unrestricted_move_settings(secured: bool) {
    let f = Fixture::new().await;
    let path = f.state.manager.base_path.join("a/settings.json");
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("settings.json", &path).unwrap();
    let key = review_key(&f, &["*"], secured);
    let (status, body) = f
        .call(
            "POST",
            "/1/indexes/a/operation",
            json!({"operation":"move","destination":"a_b"}),
            &key,
        )
        .await;
    let failed = if status == StatusCode::OK {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = f
                    .call(
                        "GET",
                        &format!("/1/task/{}", body["taskID"]),
                        Value::Null,
                        ADMIN,
                    )
                    .await;
                if result.0 != StatusCode::OK {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    } else {
        (status, body.clone())
    };
    std::fs::remove_file(&path).unwrap();
    std::fs::write(path, saved).unwrap();
    assert_eq!(
        f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a"
    );
    assert_eq!(
        f.call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a_b"
    );
    f.state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(failed.0, StatusCode::BAD_REQUEST, "{:?}", failed);
    assert_eq!(failed.1["code"], "move_failed");
}
#[cfg(unix)]
#[tokio::test]
async fn r2_unrestricted_parent_keeps_main_move() {
    r2_unrestricted_move_settings(false).await;
}
#[cfg(unix)]
#[tokio::test]
async fn r2_unrestricted_secured_keeps_main_move() {
    r2_unrestricted_move_settings(true).await;
}

#[tokio::test]
async fn r2_unrestricted_linked_move_publishes_and_replays() {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    let key = review_key(&f, &["*"], false);
    let request = json!({"operation":"move","destination":"dest","requestId":"unrestricted-links"});
    let first = f
        .mutate("/1/indexes/a/operation", "POST", request.clone(), &key)
        .await;
    assert_eq!(first.0, StatusCode::OK, "{:?}", first);
    let repeat = f
        .call("POST", "/1/indexes/a/operation", request.clone(), &key)
        .await;
    assert_eq!(repeat.0, StatusCode::OK, "{:?}", repeat);
    assert_eq!(repeat.1["taskID"], first.1["taskID"]);
    // This finite key covers every CURRENT name, so only the original
    // receipt's uncaptured scope can deny the replay.
    let narrow = review_key(&f, &["a", "a_b", "dest"], false);
    let replay = f
        .call("POST", "/1/indexes/a/operation", request, &narrow)
        .await;
    assert_eq!(replay.0, StatusCode::FORBIDDEN, "{replay:?}");
    assert!(replay.1.get("taskID").is_none());
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a"
    );
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn r2_scoped_copy_fallback_installs_authorized_links() {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    let before = f.destination().await;
    let key = review_key(&f, &["a", "a_b", "fresh"], false);
    assert!(!f.state.manager.base_path.join("fresh").exists());
    let response = f
        .mutate(
            "/1/indexes/a/operation",
            "POST",
            json!({"operation":"copy","destination":"fresh","scope":["settings"]}),
            &key,
        )
        .await;
    assert_eq!(response.0, StatusCode::OK, "{:?}", response);
    assert_eq!(
        f.call("GET", "/1/indexes/fresh/settings", Value::Null, ADMIN)
            .await
            .1["replicas"],
        json!(["a_b"])
    );
    assert_eq!(
        f.call("GET", "/1/indexes/fresh/kept", Value::Null, ADMIN)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(f.destination().await, before);
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_http_move_refuses_link_added_after_admission() {
    use flapjack::index::manager::{MoveTestAction, MoveTestPause, MoveTestStep};
    let f = Arc::new(Fixture::new().await);
    f.mutate(
        "/1/indexes/dest/kept",
        "PUT",
        json!({"owner":"dest"}),
        ADMIN,
    )
    .await;
    let key = review_key(&f, &["a", "dest"], false);
    let pause = Arc::new(MoveTestPause::default());
    f.state.manager.set_move_test_hook(
        MoveTestStep::BeforeFences,
        MoveTestAction::Pause(pause.clone()),
    );
    let sending = f.clone();
    let pending = tokio::spawn(async move {
        sending
            .call(
                "POST",
                "/1/indexes/a/operation",
                json!({"operation":"move","destination":"dest"}),
                &key,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    f.mutate(
        "/1/indexes/a/settings",
        "PUT",
        json!({"replicas":["a_b"]}),
        ADMIN,
    )
    .await;
    pause.resume();
    let response = pending.await.unwrap();
    assert_eq!(response.0, StatusCode::OK, "{:?}", response);
    let (status, failed) = f
        .call(
            "GET",
            &format!("/1/task/{}", response.1["taskID"]),
            Value::Null,
            ADMIN,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["code"], "move_failed");
    assert_eq!(
        f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "a"
    );
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "dest"
    );
    f.state.manager.graceful_shutdown().await;
}

struct ReleaseCopy(Option<std::sync::mpsc::SyncSender<()>>);
impl Drop for ReleaseCopy {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_http_scoped_copy_fallback_refuses_link_added_after_admission() {
    let f = Arc::new(Fixture::new().await);
    f.mutate(
        "/1/indexes/dest/kept",
        "PUT",
        json!({"owner":"dest"}),
        ADMIN,
    )
    .await;
    let before = f
        .call("GET", "/1/indexes/dest/settings", Value::Null, ADMIN)
        .await;
    let configured = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"embedders":{"manual":{"source":"userProvided","dimensions":2}}}),
            ADMIN,
        )
        .await;
    assert_eq!(configured.0, StatusCode::OK, "{:?}", configured);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release = ReleaseCopy(Some(release_tx));
    let release_rx = std::sync::Mutex::new(release_rx);
    let _hook = f
        .state
        .manager
        .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
            if tenant == "dest" && phase == "copy-scope-fallback" {
                entered_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
            }
        }));
    let key = review_key(&f, &["a", "dest"], false);
    let copying = f.clone();
    let copy = tokio::spawn(async move {
        copying
            .call(
                "POST",
                "/1/indexes/a/operation",
                json!({"operation":"copy","destination":"dest","scope":["settings"]}),
                &key,
            )
            .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    // The embedder change made the existing fast path return None and drop
    // its fences. The captured scope is fixed before this administrator edit.
    let linked = f
        .mutate(
            "/1/indexes/a/settings",
            "PUT",
            json!({"replicas":["a_b"]}),
            ADMIN,
        )
        .await;
    assert_eq!(linked.0, StatusCode::OK, "{:?}", linked);
    assert_eq!(
        f.call("GET", "/1/indexes/a/settings", Value::Null, ADMIN)
            .await
            .1["replicas"],
        json!(["a_b"])
    );
    drop(release);
    let response = copy.await.unwrap();
    assert_eq!(
        response,
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403})
        )
    );
    assert_eq!(
        f.call("GET", "/1/indexes/dest/kept", Value::Null, ADMIN)
            .await
            .1["owner"],
        "dest"
    );
    assert_eq!(
        f.call("GET", "/1/indexes/dest/settings", Value::Null, ADMIN)
            .await,
        before
    );
    f.state.manager.graceful_shutdown().await;
}

async fn r2_unrestricted_copy_matches_main(source_bad: bool, scoped: bool) {
    let f = Fixture::new().await;
    f.mutate(
        "/1/indexes/expected/settings",
        "PUT",
        json!({"userData":{"owner":"a_b"}}),
        ADMIN,
    )
    .await;
    f.mutate(
        "/1/indexes/expected/kept",
        "PUT",
        json!({"owner":"a_b"}),
        ADMIN,
    )
    .await;
    let original = std::fs::read(f.state.manager.base_path.join("a/settings.json")).unwrap();
    if source_bad {
        std::fs::write(
            f.state.manager.base_path.join("a/settings.json"),
            br#""unloadable-settings""#,
        )
        .unwrap();
    } else {
        for name in ["a_b", "expected"] {
            std::fs::write(
                f.state.manager.base_path.join(name).join("settings.json"),
                br#""unloadable-settings""#,
            )
            .unwrap();
        }
    }
    let scope = scoped.then(|| vec!["settings".to_owned()]);
    // None is the unchanged trusted/core path used on main. Compare the real
    // HTTP request to its status AND resulting bytes, not just an error shape.
    let expected = f
        .state
        .manager
        .copy_index_from_request("a", "expected", scope.as_deref(), None)
        .await;
    let expected_status = match expected {
        Ok(task) => {
            f.wait(task.numeric_id).await;
            StatusCode::OK
        }
        Err(error) => error.status_code(),
    };
    let key = review_key(&f, &[], false);
    let mut request = json!({"operation":"copy","destination":"a_b"});
    if scoped {
        request["scope"] = json!(["settings"]);
    }
    let response = f
        .call("POST", "/1/indexes/a/operation", request, &key)
        .await;
    if response.0.is_success() {
        f.wait(response.1["taskID"].as_i64().unwrap()).await;
    }
    let expected_bytes =
        std::fs::read(f.state.manager.base_path.join("expected/settings.json")).unwrap();
    let actual_bytes = std::fs::read(f.state.manager.base_path.join("a_b/settings.json")).unwrap();
    std::fs::write(f.state.manager.base_path.join("a/settings.json"), original).unwrap();
    f.state.manager.graceful_shutdown().await;
    assert_eq!(response.0, expected_status, "{:?}", response);
    assert_eq!(actual_bytes, expected_bytes);
}
#[tokio::test]
async fn r2_unrestricted_copy_bad_source_main() {
    r2_unrestricted_copy_matches_main(true, false).await;
}
#[tokio::test]
async fn r2_unrestricted_copy_bad_destination_main() {
    r2_unrestricted_copy_matches_main(false, false).await;
}
#[tokio::test]
async fn r2_unrestricted_scoped_bad_source_main() {
    r2_unrestricted_copy_matches_main(true, true).await;
}
#[tokio::test]
async fn r2_unrestricted_scoped_bad_destination_main() {
    r2_unrestricted_copy_matches_main(false, true).await;
}
