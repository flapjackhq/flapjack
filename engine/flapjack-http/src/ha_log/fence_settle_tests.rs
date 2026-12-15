use super::*;
use crate::test_helpers::{
    build_test_router_for_state, EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    admin: bool,
) -> (StatusCode, Value) {
    call_with_key(app, method, path, body, admin.then_some("fence-test-admin")).await
}

async fn call_with_key(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    key: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-algolia-application-id", "flapjack");
    if let Some(key) = key {
        request = request.header("x-algolia-api-key", key);
    }
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        app.clone().oneshot(
            request
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (
        status,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        },
    )
}

fn router(state: Arc<crate::handlers::AppState>, root: &tempfile::TempDir) -> Router {
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        &root.path().join("keys"),
        "fence-test-admin",
    ));
    build_test_router_for_state(state, root, Some(keys), root.path())
}

#[tokio::test]
async fn compiled_settle_marker_does_not_imply_runtime_route() {
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let app = router(state.clone(), &root);
    let (status, body) = call(&app, "GET", "/internal/build-info", Value::Null, true).await;
    assert!(state.manager.ha_log().is_none());
    assert_eq!(
        call(&app, "POST", "/internal/ha/settle/docs", json!({}), true)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["features"]
            .as_array()
            .unwrap()
            .contains(&json!("fence_control_settle")),
        "{body}"
    );
}

struct ReleaseAccepted(Option<std::sync::mpsc::Sender<()>>);
impl Drop for ReleaseAccepted {
    fn drop(&mut self) {
        if let Some(send) = self.0.take() {
            let _ = send.send(());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn fenced_settle_waits_for_accepted_write_and_keeps_other_writes_closed() {
    let _env = ENV_MUTEX.lock().unwrap();
    let server = super::snapshot_capture_tests::store().await;
    let root = tempfile::tempdir().unwrap();
    let pending_path = root.path().join("settle-pending");
    let _guards = [
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri()),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "fence-settle"),
        EnvVarRestoreGuard::set(
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"docs":"writer-docs","following":"following-docs"}"#,
        ),
        EnvVarRestoreGuard::set(
            "FLAPJACK_HA_TEST_SETTLE_PENDING_FILE",
            pending_path.to_str().unwrap(),
        ),
    ];
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    state.manager.create_tenant("docs").unwrap();
    state.manager.create_tenant("following").unwrap();
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    assert!(state
        .manager
        .ha_log()
        .unwrap()
        .promote(&state.manager, "docs", 1)
        .await
        .unwrap());
    let no_auth = build_test_router_for_state(state.clone(), &root, None, root.path());
    assert!(flapjack::build_info()
        .features
        .iter()
        .any(|f| f == "fence_control_settle"));
    let no_auth_status = call(
        &no_auth,
        "POST",
        "/internal/ha/settle/docs",
        json!({}),
        false,
    )
    .await
    .0;
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        &root.path().join("keys"),
        "fence-test-admin",
    ));
    let (_, restricted) = keys.create_key(crate::auth::ApiKey {
        hash: String::new(),
        salt: String::new(),
        hmac_key: None,
        created_at: 0,
        acl: vec!["search".into()],
        description: "settle refusal".into(),
        indexes: vec![],
        max_hits_per_query: 0,
        max_queries_per_ip_per_hour: 0,
        query_parameters: String::new(),
        referers: vec![],
        validity: 0,
        restrict_sources: None,
    });
    let app = build_test_router_for_state(state.clone(), &root, Some(keys), root.path());
    // Own-key read proves this is a valid key, not an invalid-key refusal.
    let valid = call_with_key(
        &app,
        "GET",
        &format!("/1/keys/{restricted}"),
        Value::Null,
        Some(&restricted),
    )
    .await;
    assert_eq!(valid.0, StatusCode::OK);
    for key in [None, Some(restricted.as_str())] {
        let denied = call_with_key(&app, "POST", "/internal/ha/settle/docs", json!({}), key).await;
        assert_eq!(denied.0, StatusCode::FORBIDDEN, "{denied:?}");
    }
    let following_unfenced = call(
        &app,
        "POST",
        "/internal/ha/settle/following",
        json!({}),
        true,
    )
    .await;
    let (entered, observed) = std::sync::mpsc::channel();
    let (send, receive) = std::sync::mpsc::channel();
    let release = ReleaseAccepted(Some(send));
    let receive = std::sync::Mutex::new(receive);
    let hook = flapjack::index::manager::replacement_overlay_test_support::before_http_commit(
        "docs",
        Arc::new(move |_| {
            entered.send(()).unwrap();
            receive
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    // An HTTP waiter may already have expired, leaving this accepted task alive.
    // Admit through the real queue before fencing, without holding an HTTP permit.
    let task = state
        .manager
        .admit_ha_document_actions(
            "docs",
            vec![flapjack::index::write_queue::WriteAction::Upsert(
                flapjack::Document::from_json(&json!({"objectID":"held","body":"durable"}))
                    .unwrap(),
            )],
        )
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let (status, _) = call(
        &app,
        "POST",
        "/internal/release-write-fence/acquire",
        json!({"transactionId":"fence-settle-test"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let before = state.manager.tenant_tasks_snapshot_for_test("docs").len();
    let (refused, _) = call(
        &app,
        "POST",
        "/1/indexes/docs/batch",
        json!({"requests":[{"action":"addObject","body":{"objectID":"refused"}}]}),
        true,
    )
    .await;
    assert_eq!(refused, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        state.manager.tenant_tasks_snapshot_for_test("docs").len(),
        before
    );
    let unauthenticated = call(&app, "POST", "/internal/ha/settle/docs", json!({}), false).await;
    let restricted_denied = call_with_key(
        &app,
        "POST",
        "/internal/ha/settle/docs",
        json!({}),
        Some(&restricted),
    )
    .await;
    assert_eq!(
        restricted_denied.0,
        StatusCode::FORBIDDEN,
        "{restricted_denied:?}"
    );
    let request = app.clone();
    let settle = tokio::spawn(async move {
        call(
            &request,
            "POST",
            "/internal/ha/settle/docs",
            json!({}),
            true,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pending_path.exists() && !settle.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let waited_for_task = pending_path.exists() && !settle.is_finished();
    if pending_path.exists() {
        assert!(
            std::fs::read_to_string(&pending_path)
                .unwrap()
                .parse::<usize>()
                .unwrap()
                >= 1
        );
    }
    // Release before asserting the new contract, including on the RED path.
    drop(hook);
    drop(release);
    let (status, body) = settle.await.unwrap();
    state
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = call(
                &app,
                "GET",
                &format!("/1/indexes/docs/task/{}", task.numeric_id),
                Value::Null,
                true,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["status"] == "published" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let following = call(
        &app,
        "POST",
        "/internal/ha/settle/following",
        json!({}),
        true,
    )
    .await;
    let fence = state.global_mutation_fence.status().await.unwrap();
    let stored = state.manager.get_document("docs", "held").unwrap().unwrap();
    assert!(state
        .manager
        .get_document("docs", "refused")
        .unwrap()
        .is_none());
    state.manager.drain_all_write_queues().await.unwrap();
    assert!(
        waited_for_task,
        "settle returned before the held task: {status} {body}"
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["taskID"].is_i64(), "{body}");
    assert_eq!(
        unauthenticated.0,
        StatusCode::FORBIDDEN,
        "{unauthenticated:?}"
    );
    assert_eq!(
        following.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{following:?}"
    );
    assert_eq!(
        following, following_unfenced,
        "fence must not mask role refusal"
    );
    assert_eq!(no_auth_status, StatusCode::NOT_FOUND);
    assert_eq!(fence.transaction_id, "fence-settle-test");
    assert_eq!(stored.to_json()["body"], "durable");
}
