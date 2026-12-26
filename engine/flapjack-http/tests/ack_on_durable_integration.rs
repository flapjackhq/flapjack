//! Stub summary for engine/flapjack-http/tests/ack_on_durable_integration.rs.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Extension;
use axum::Json;
use dashmap::DashMap;
use flapjack::dictionaries::manager::DictionaryManager;
use flapjack::error::FlapjackError;
use flapjack::index::settings::IndexSettings;
use flapjack::recommend::RecommendConfig;
use flapjack::types::{Document, FieldValue, TaskStatus};
use flapjack::IndexManager;
use flapjack_http::auth::AuthenticatedAppId;
use flapjack_http::dto::DeleteByQueryRequest;
use flapjack_http::handlers::metrics::MetricsState;
use flapjack_http::handlers::migration::{MigrationJobRunner, DEFAULT_ASYNC_MIGRATION_CAPACITY};
use flapjack_http::handlers::objects::PartialUpdateParams;
use flapjack_http::handlers::{
    add_documents, delete_by_query, delete_object, partial_update_object, AppState,
};
use flapjack_http::idempotency::IdempotencyCache;
use flapjack_http::pause_registry::PausedIndexes;
use flapjack_http::usage_middleware::TenantUsageCounters;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::time::{sleep, Instant};

const DEFAULT_WRITE_DURABLE_TIMEOUT_MS_FOR_TEST: u64 = 30_000;
static DURABLE_TIMEOUT_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// TODO: Document make_state.
fn make_state(tmp: &TempDir) -> Arc<AppState> {
    let manager = IndexManager::new(tmp.path());
    let dictionary_manager = Arc::new(DictionaryManager::new(tmp.path()));
    manager.set_dictionary_manager(Arc::clone(&dictionary_manager));

    Arc::new(AppState {
        manager: Arc::clone(&manager),
        key_store: None,
        replication_manager: None,
        ssl_manager: None,
        analytics_engine: None,
        recommend_config: RecommendConfig::default(),
        experiment_store: None,
        dictionary_manager,
        metrics_state: Some(MetricsState::new()),
        usage_counters: Arc::new(DashMap::<String, TenantUsageCounters>::new()),
        usage_persistence: None,
        paused_indexes: PausedIndexes::new(),
        global_mutation_fence: flapjack_http::pause_registry::GlobalMutationFence::open(tmp.path())
            .unwrap(),
        geoip_reader: None,
        notification_service: None,
        start_time: std::time::Instant::now(),
        conversation_store: flapjack_http::conversation_store::ConversationStore::default_shared(),
        embedder_store: Arc::new(flapjack_http::embedder_store::EmbedderStore::new()),
        migration_runner: Arc::new(MigrationJobRunner::new(
            manager,
            None,
            DEFAULT_ASYNC_MIGRATION_CAPACITY,
        )),
        bulk_replace_max_bytes: 4 * 1024 * 1024 * 1024,
        idempotency_cache: Arc::new(IdempotencyCache::new(Duration::from_secs(300))),
        background_task_health: Arc::new(
            flapjack_http::background_tasks::BackgroundTaskHealth::default(),
        ),
    })
}

/// TODO: Document post_single_doc.
async fn post_single_doc(
    state: &Arc<AppState>,
    index: &str,
    object_id: &str,
) -> axum::http::Response<Body> {
    let body = json!({
        "objectID": object_id,
        "title": format!("title-{object_id}"),
    });

    add_documents(
        State(Arc::clone(state)),
        Extension(AuthenticatedAppId("ack-test-app".to_string())),
        Path(index.to_string()),
        flapjack_http::auth::RequestKey::default(),
        HeaderMap::new(),
        Json(body),
    )
    .await
    .expect("handler should produce response")
}

async fn delete_single_doc(
    state: &Arc<AppState>,
    index: &str,
    object_id: &str,
) -> Result<axum::response::Response, FlapjackError> {
    delete_object(
        State(Arc::clone(state)),
        Path((index.to_string(), object_id.to_string())),
    )
    .await
}

async fn response_json(resp: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body should read");
    serde_json::from_slice(&bytes).expect("response body should be valid json")
}

fn extract_numeric_task_id(payload: &Value, context: &str) -> i64 {
    payload["taskID"]
        .as_i64()
        .unwrap_or_else(|| panic!("{context} response should include numeric taskID: {payload}"))
}

/// TODO: Document wait_for_task_terminal.
async fn wait_for_task_terminal(
    manager: &Arc<IndexManager>,
    numeric_task_id: i64,
    timeout: Duration,
) -> TaskStatus {
    let deadline = Instant::now() + timeout;
    let key = numeric_task_id.to_string();

    loop {
        let status = manager
            .get_task(&key)
            .expect("task should be present")
            .status;
        match status {
            TaskStatus::Enqueued | TaskStatus::Processing => {
                if Instant::now() >= deadline {
                    panic!("task {numeric_task_id} did not reach terminal status in {timeout:?}");
                }
                sleep(Duration::from_millis(10)).await;
            }
            done => return done,
        }
    }
}

/// TODO: Document seed_committed_doc.
async fn seed_committed_doc(
    state: &Arc<AppState>,
    manager: &Arc<IndexManager>,
    tenant: &str,
    object_id: &str,
    context: &str,
) {
    let seed_resp = post_single_doc(state, tenant, object_id).await;
    assert_eq!(
        seed_resp.status(),
        StatusCode::OK,
        "{context}: seed write must ACK 200 before exercising the delete path"
    );
    let seed_payload = response_json(seed_resp).await;
    let seed_task = extract_numeric_task_id(&seed_payload, context);
    let seed_status = wait_for_task_terminal(manager, seed_task, Duration::from_secs(5)).await;
    assert!(
        matches!(seed_status, TaskStatus::Succeeded),
        "{context}: seed write must durably commit before the delete probe, got {seed_status:?}"
    );
}

fn tenant_string_task_ids_for_test(manager: &Arc<IndexManager>, tenant: &str) -> HashSet<String> {
    manager
        .tenant_tasks_snapshot_for_test(tenant)
        .into_iter()
        .map(|task| task.id)
        .collect()
}

fn accepted_new_tenant_task_id_for_test(
    manager: &Arc<IndexManager>,
    tenant: &str,
    baseline_task_ids: &HashSet<String>,
    context: &str,
) -> i64 {
    manager
        .tenant_tasks_snapshot_for_test(tenant)
        .into_iter()
        .find(|task| !baseline_task_ids.contains(&task.id))
        .map(|task| task.numeric_id)
        .unwrap_or_else(|| {
            panic!("{context}: request should create one new tenant task id for error reporting")
        })
}

fn make_doc(id: usize) -> Document {
    Document {
        id: format!("doc-{id}"),
        fields: std::collections::HashMap::from([(
            "title".to_string(),
            FieldValue::Text(format!("queued-{id}")),
        )]),
    }
}

fn enqueue_until_queue_full(
    manager: &Arc<IndexManager>,
    tenant: &str,
    context: &str,
) -> FlapjackError {
    const MAX_ENQUEUE_ATTEMPTS: usize = 10_000;

    for i in 0..MAX_ENQUEUE_ATTEMPTS {
        match manager.add_documents(tenant, vec![make_doc(i)]) {
            Ok(_) => continue,
            Err(error) => {
                assert!(
                    matches!(error, FlapjackError::QueueFull),
                    "{context}: first enqueue failure must stay on the QueueFull boundary, got {error:?}"
                );
                assert!(
                    i > 0,
                    "{context}: queue should admit at least one write before saturating"
                );
                return error;
            }
        }
    }

    panic!("{context}: queue did not report QueueFull within {MAX_ENQUEUE_ATTEMPTS} enqueues");
}

fn configure_primary_standard_replica(base: &std::path::Path, primary: &str, replica: &str) {
    let primary_dir = base.join(primary);
    std::fs::create_dir_all(&primary_dir).expect("primary dir should exist");
    let settings_path = primary_dir.join("settings.json");
    let mut settings = if settings_path.exists() {
        IndexSettings::load(&settings_path).expect("existing primary settings should load")
    } else {
        IndexSettings::default()
    };
    settings.replicas = Some(vec![replica.to_string()]);
    settings
        .save(&settings_path)
        .expect("replica config should persist");
}

struct DurableTimeoutEnvOverrideGuard {
    previous: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for DurableTimeoutEnvOverrideGuard {
    fn drop(&mut self) {
        // SAFETY: Guard owns serialization lock for the full override lifetime,
        // so no sibling test in this binary can mutate the same env var while
        // the restore runs.
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS", value),
                None => std::env::remove_var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS"),
            }
        }
    }
}

fn recover_poisoned_lock<T>(
    result: std::sync::LockResult<std::sync::MutexGuard<'_, T>>,
) -> std::sync::MutexGuard<'_, T> {
    result.unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn set_durable_timeout_env_for_test(timeout_ms: u64) -> DurableTimeoutEnvOverrideGuard {
    // A failed assertion must not reduce the rest of this integration target to
    // setup-only PoisonError failures. The original panic remains reported by the
    // test harness, while later tests still exercise their contracts.
    let lock = recover_poisoned_lock(DURABLE_TIMEOUT_ENV_LOCK.lock());
    let previous = std::env::var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS").ok();
    // SAFETY: Writes are serialized by the process-wide lock above, and the Drop
    // impl restores prior state before releasing that lock.
    unsafe {
        std::env::set_var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS", timeout_ms.to_string());
    }
    DurableTimeoutEnvOverrideGuard {
        previous,
        _lock: lock,
    }
}

fn set_default_durable_timeout_env_for_test() -> DurableTimeoutEnvOverrideGuard {
    // Rust integration tests share one process environment while the harness runs
    // tests concurrently. Tests that assert normal 200 durability must hold the
    // same lock as timeout-injection tests so they never inherit a sibling's
    // intentionally tiny `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS`.
    set_durable_timeout_env_for_test(DEFAULT_WRITE_DURABLE_TIMEOUT_MS_FOR_TEST)
}

#[test]
fn test_environment_lock_recovery_preserves_later_test_coverage() {
    let lock = std::sync::Mutex::new(());
    let guard = lock.lock().expect("fresh local lock should acquire");
    let poisoned = std::sync::PoisonError::new(guard);
    let recovered = recover_poisoned_lock(Err(poisoned));
    drop(recovered);
}

/// TODO: Document test_durable_timeout_env_override_requires_isolation.
#[test]
fn test_durable_timeout_env_override_requires_isolation() {
    let first_override = set_durable_timeout_env_for_test(111);
    let observed = std::env::var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS")
        .expect("timeout override should be visible while test holds it");

    assert_eq!(
        observed, "111",
        "first override should be visible while its guard is held"
    );
    assert!(
        DURABLE_TIMEOUT_ENV_LOCK.try_lock().is_err(),
        "override guard should hold the env lock until drop"
    );
    drop(first_override);

    let second_override = set_durable_timeout_env_for_test(222);
    let observed = std::env::var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS")
        .expect("timeout override should be visible after reacquiring lock");
    drop(second_override);

    assert_eq!(
        observed, "222",
        "second override should be visible after the first guard releases the lock"
    );
}

/// TODO: Document test_http_200_implies_tantivy_durable.
#[tokio::test(flavor = "current_thread")]
async fn test_http_200_implies_tantivy_durable() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let manager = Arc::clone(&state.manager);
    let tenant = "durability_red";
    manager
        .create_tenant(tenant)
        .expect("tenant should exist before single-doc add path");

    let warmup_resp = post_single_doc(&state, tenant, "warmup-doc").await;
    assert_eq!(
        warmup_resp.status(),
        StatusCode::OK,
        "warm-up write must ACK 200"
    );
    let warmup_payload = response_json(warmup_resp).await;
    let warmup_task = extract_numeric_task_id(&warmup_payload, "warm-up");
    let warmup_status = wait_for_task_terminal(&manager, warmup_task, Duration::from_secs(5)).await;
    assert!(
        matches!(warmup_status, TaskStatus::Succeeded),
        "warm-up write should commit before inducing the defect, got {warmup_status:?}"
    );
    let write_resp = post_single_doc(&state, tenant, "lost-after-200").await;
    assert_eq!(
        write_resp.status(),
        StatusCode::OK,
        "defect-triggering HTTP write must ACK 200"
    );

    drop(state);

    let reopened = IndexManager::new(tmp.path());
    reopened
        .create_tenant(tenant)
        .expect("tenant should reopen from disk");

    let persisted = reopened
        .get_document(tenant, "lost-after-200")
        .expect("document lookup should succeed");

    assert!(
        persisted.is_some(),
        "expected ACKed doc to be durable after restart; HEAD silently drops it"
    );
}

/// TODO: Document test_queue_full_returns_429_retry_after.
#[tokio::test(flavor = "current_thread")]
async fn test_queue_full_returns_429_retry_after() {
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let tenant = "queue_full_guardrail";

    state
        .manager
        .create_tenant(tenant)
        .expect("tenant should create");

    let error = enqueue_until_queue_full(&state.manager, tenant, "queue full guardrail");
    assert!(
        matches!(error, FlapjackError::QueueFull),
        "overflow must return QueueFull (429 path), got {error:?}"
    );

    let response = error.into_response();
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "QueueFull must map to HTTP 429"
    );
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok());
    assert_eq!(
        retry_after,
        Some("1"),
        "QueueFull response must include Retry-After: 1"
    );
}

/// TODO: Document test_commit_failure_returns_5xx.
#[tokio::test(flavor = "current_thread")]
async fn test_commit_failure_returns_5xx() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let tenant = "commit_fail_red";
    state
        .manager
        .create_tenant(tenant)
        .expect("tenant should exist before single-doc add path");

    let warmup_resp = post_single_doc(&state, tenant, "warmup").await;
    assert_eq!(
        warmup_resp.status(),
        StatusCode::OK,
        "warm-up write must ACK 200"
    );
    let warmup_payload = response_json(warmup_resp).await;
    let warmup_task = extract_numeric_task_id(&warmup_payload, "warm-up");
    let warmup_status =
        wait_for_task_terminal(&state.manager, warmup_task, Duration::from_secs(5)).await;
    assert!(
        matches!(warmup_status, TaskStatus::Succeeded),
        "warm-up write should commit before inducing commit failure, got {warmup_status:?}"
    );

    let baseline_task_ids = tenant_string_task_ids_for_test(&state.manager, tenant);
    let _commit_failure = state.manager.fail_next_commit_for_test(tenant);

    let write_resp = post_single_doc(&state, tenant, "commit-should-fail").await;
    let write_status = write_resp.status();
    let write_payload = response_json(write_resp).await;
    let accepted_write_task_id = accepted_new_tenant_task_id_for_test(
        &state.manager,
        tenant,
        &baseline_task_ids,
        "commit-failure write",
    );
    let queued_status = wait_for_task_terminal(
        &state.manager,
        accepted_write_task_id,
        Duration::from_secs(5),
    )
    .await;
    assert!(
        matches!(queued_status, TaskStatus::Failed(_)),
        "injected commit failure must produce an actual failed queued task before asserting HTTP contract, got {queued_status:?}"
    );

    assert_eq!(
        write_status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "injected commit failure must surface as exact 500, never a false ACK"
    );
    assert_eq!(
        write_payload,
        json!({
            "taskID": accepted_write_task_id,
            "message": "Internal server error",
            "status": 500,
        }),
        "commit-failure response must preserve the accepted task and sanitized error envelope"
    );
}

/// TODO: Document test_delete_object_restart_returns_bounded_503.
#[tokio::test(flavor = "current_thread")]
async fn test_delete_object_restart_returns_bounded_503() {
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let manager = Arc::clone(&state.manager);
    let tenant = "delete_restart_red";
    manager
        .create_tenant(tenant)
        .expect("tenant should exist before delete path");

    seed_committed_doc(&state, &manager, tenant, "seed-doc", "delete restart probe").await;
    assert!(
        manager
            .get_document(tenant, "seed-doc")
            .expect("seed lookup should succeed")
            .is_some(),
        "seed precondition failed: expected object to exist before delete"
    );

    let _timeout_override = set_durable_timeout_env_for_test(100);

    // Cancellation cannot stop a batch already inside the native commit. Keep
    // that batch held through the delete's deadline, so this is genuinely an
    // uncertain abort rather than a successfully compensated stopped worker.
    let (_commit_hook, entered, release) = hold_commits(&manager, tenant);
    let parking = manager
        .add_documents(tenant, vec![make_doc(0)])
        .expect("parking write should be admitted");
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("parking write must reach its held native commit");

    let baseline_task_ids = tenant_string_task_ids_for_test(&manager, tenant);
    let state_for_delete = Arc::clone(&state);
    let delete_future =
        tokio::spawn(async move { delete_single_doc(&state_for_delete, tenant, "seed-doc").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let saw_new_queued_task = manager
                .tenant_tasks_snapshot_for_test(tenant)
                .into_iter()
                .any(|task| {
                    !baseline_task_ids.contains(&task.id)
                        && matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing)
                });
            if saw_new_queued_task {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("delete task should reach enqueued/processing before induced restart");
    let accepted_delete_task_id = accepted_new_tenant_task_id_for_test(
        &manager,
        tenant,
        &baseline_task_ids,
        "delete restart probe",
    );
    assert!(
        manager.abort_tenant_write_task_for_test(tenant),
        "write task must be present so restart defect can be induced"
    );

    let bounded = tokio::time::timeout(Duration::from_millis(300), delete_future).await;

    let joined = bounded.expect("delete request should complete within bounded timeout window");
    let delete_result = joined.expect("delete task should join cleanly");
    let response = delete_result.expect("an uncertain abort should render its bounded timeout");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get("retry-after").is_none());
    assert_eq!(
        response
            .headers()
            .get("x-flapjack-write-ambiguous")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("timed-out delete error body should be readable");
    let response_json: Value = serde_json::from_slice(&response_body)
        .expect("timed-out delete error should be valid json");
    assert!(response_json["message"]
        .as_str()
        .unwrap()
        .contains("unknown"));
    assert_eq!(
        response_json["taskID"].as_i64(),
        Some(accepted_delete_task_id),
        "timed-out durable delete must preserve the exact accepted delete taskID"
    );
    let response_status = response_json["status"]
        .as_u64()
        .expect("error response status should be numeric");
    assert_eq!(
        response_status, 503,
        "timed-out durable delete payload status should be 503"
    );
    drop(release);
    assert!(matches!(
        wait_for_task_terminal(&manager, parking.numeric_id, Duration::from_secs(5)).await,
        TaskStatus::Succeeded
    ));
    manager.graceful_shutdown().await;
}

/// TODO: Document test_delete_object_replica_durable_failure_preserves_task_id.
#[tokio::test(flavor = "current_thread")]
async fn test_delete_object_replica_durable_failure_preserves_task_id() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let manager = Arc::clone(&state.manager);
    let tenant = "delete_replica_timeout";
    let replica = "delete_replica_timeout_std";
    manager
        .create_tenant(tenant)
        .expect("primary tenant should be creatable");
    manager
        .create_tenant(replica)
        .expect("replica tenant should be creatable");
    configure_primary_standard_replica(tmp.path(), tenant, replica);

    seed_committed_doc(
        &state,
        &manager,
        tenant,
        "seed-doc",
        "replica durable failure probe",
    )
    .await;

    let _replica_commit_failure = manager.fail_next_commit_for_test(replica);

    let primary_baseline_task_ids = tenant_string_task_ids_for_test(&manager, tenant);
    let response = delete_single_doc(&state, tenant, "seed-doc")
        .await
        .expect("accepted primary delete must surface mapped durable failure response when replica commit fails");

    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "injected replica commit failure must surface as exact 500"
    );
    let accepted_primary_delete_task_id = accepted_new_tenant_task_id_for_test(
        &manager,
        tenant,
        &primary_baseline_task_ids,
        "replica durable failure probe",
    );
    let response_json = response_json(response).await;
    assert_eq!(
        response_json,
        json!({
            "taskID": accepted_primary_delete_task_id,
            "message": "Internal server error",
            "status": 500,
        }),
        "replica failure must preserve the accepted primary taskID and sanitized error envelope"
    );
}

/// TODO: Document test_delete_object_replica_queue_full_preserves_task_id_and_retry_after.
#[tokio::test(flavor = "current_thread")]
async fn test_delete_object_replica_queue_full_preserves_task_id_and_retry_after() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let manager = Arc::clone(&state.manager);
    let tenant = "delete_replica_queue_full";
    let replica = "delete_replica_queue_full_std";
    manager
        .create_tenant(tenant)
        .expect("primary tenant should be creatable");
    manager
        .create_tenant(replica)
        .expect("replica tenant should be creatable");
    configure_primary_standard_replica(tmp.path(), tenant, replica);

    let seed_resp = post_single_doc(&state, tenant, "seed-doc").await;
    assert_eq!(
        seed_resp.status(),
        StatusCode::OK,
        "seed write must ACK 200 before replica QueueFull probe"
    );
    let seed_payload = response_json(seed_resp).await;
    let seed_task = extract_numeric_task_id(&seed_payload, "seed");
    let seed_status = wait_for_task_terminal(&manager, seed_task, Duration::from_secs(5)).await;
    assert!(
        matches!(seed_status, TaskStatus::Succeeded),
        "seed write should commit before replica QueueFull probe, got {seed_status:?}"
    );

    let replica_seed_tasks = manager.tenant_tasks_snapshot_for_test(replica);
    assert!(
        !replica_seed_tasks.is_empty(),
        "seed must reach the replica"
    );
    for task in replica_seed_tasks {
        let status =
            wait_for_task_terminal(&manager, task.numeric_id, Duration::from_secs(5)).await;
        assert!(
            matches!(status, TaskStatus::Succeeded),
            "replica seed must commit"
        );
    }

    // A stopped writer drops its receiver: that tests a closed queue, not saturation.
    // Park the live receiver at a controlled boundary before filling its queue.
    let (resume_replica, resume_rx) = std::sync::mpsc::channel::<()>();
    let resume_rx = std::sync::Mutex::new(resume_rx);
    let entered = Arc::new(tokio::sync::Notify::new());
    let hook_entered = Arc::clone(&entered);
    let pause_hook = manager.set_before_tantivy_commit_hook_for_test(
        replica,
        Arc::new(move |_| {
            hook_entered.notify_one();
            // Dropping the sender also releases this hook during assertion unwinding.
            let _ = resume_rx.lock().expect("resume lock").recv();
        }),
    );
    manager
        .add_documents(replica, vec![make_doc(usize::MAX)])
        .expect("live replica must admit the hook probe");
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("replica writer must reach the controlled commit boundary");

    let error = enqueue_until_queue_full(&manager, replica, "replica queue full probe");
    assert!(
        matches!(error, FlapjackError::QueueFull),
        "replica overflow must return QueueFull, got {error:?}"
    );

    let primary_baseline_task_ids = tenant_string_task_ids_for_test(&manager, tenant);

    let response = delete_single_doc(&state, tenant, "seed-doc")
        .await
        .expect("accepted primary delete must map replica QueueFull into task-aware response");
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "replica QueueFull should surface as retryable 429"
    );
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok());
    assert_eq!(
        retry_after,
        Some("1"),
        "accepted delete with replica QueueFull must preserve Retry-After: 1"
    );
    let accepted_primary_delete_task_id = accepted_new_tenant_task_id_for_test(
        &manager,
        tenant,
        &primary_baseline_task_ids,
        "replica QueueFull probe",
    );
    let response_json = response_json(response).await;
    assert_eq!(
        response_json["taskID"].as_i64(),
        Some(accepted_primary_delete_task_id),
        "accepted delete must preserve the exact primary taskID when replica QueueFull occurs after primary accept"
    );
    drop(pause_hook);
    drop(resume_replica);
}

// ── A retried write must not damage a record (single-server indexes) ──
//
// "Cut" = the request's future dropped while its handler waits for a commit
// held by the per-index commit hook; "refuses" = that index's commit held and
// its queue filled; "then repeated" = the same request sent again once the
// queues are idle.

/// Hold every commit of `index` at the commit boundary until the returned
/// sender is dropped. `entered` is notified each time a commit reaches it.
fn hold_commits(
    manager: &Arc<IndexManager>,
    index: &str,
) -> (
    impl Drop,
    Arc<tokio::sync::Notify>,
    std::sync::mpsc::Sender<()>,
) {
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let entered = Arc::new(tokio::sync::Notify::new());
    let hook_entered = Arc::clone(&entered);
    let hook = manager.set_before_tantivy_commit_hook_for_test(
        index,
        Arc::new(move |_| {
            hook_entered.notify_one();
            // Once the sender is dropped every later commit passes at once.
            let _ = recover_poisoned_lock(release_rx.lock()).recv();
        }),
    );
    (hook, entered, release)
}

/// Park `index`'s writer at a held commit and fill its queue, so its next
/// write is refused with QueueFull. Dropping the sender lets it all commit.
async fn refuse_writes(
    manager: &Arc<IndexManager>,
    index: &str,
) -> (impl Drop, std::sync::mpsc::Sender<()>) {
    let (hook, entered, release) = hold_commits(manager, index);
    manager
        .add_documents(index, vec![make_doc(usize::MAX)])
        .expect("live index must admit the parking write");
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("writer must reach the held commit");
    enqueue_until_queue_full(manager, index, "refusing index");
    (hook, release)
}

async fn wait_until_idle(manager: &Arc<IndexManager>, indexes: &[&str]) {
    for index in indexes {
        for task in manager.tenant_tasks_snapshot_for_test(index) {
            wait_for_task_terminal(manager, task.numeric_id, Duration::from_secs(10)).await;
        }
    }
}

fn configure_standard_replicas(
    state: &Arc<AppState>,
    primary: &str,
    replicas: &[&str],
    settings: IndexSettings,
) {
    for index in std::iter::once(&primary).chain(replicas) {
        state
            .manager
            .create_tenant(index)
            .expect("index should be creatable");
    }
    let settings = IndexSettings {
        replicas: (!replicas.is_empty()).then(|| replicas.iter().map(|r| r.to_string()).collect()),
        ..settings
    };
    settings
        .save(state.manager.base_path.join(primary).join("settings.json"))
        .expect("primary settings should persist");
    state.manager.invalidate_settings_cache(primary);
}

async fn post_record(state: &Arc<AppState>, index: &str, record: Value) {
    let response = add_documents(
        State(Arc::clone(state)),
        Extension(AuthenticatedAppId("ack-test-app".to_string())),
        Path(index.to_string()),
        flapjack_http::auth::RequestKey::default(),
        HeaderMap::new(),
        Json(record),
    )
    .await
    .expect("seed write should answer");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "seed write must answer 200"
    );
}

/// The stored record as its client sees it (without the internal `_id`).
fn record_json(manager: &Arc<IndexManager>, index: &str, object_id: &str) -> Option<Value> {
    manager
        .get_document(index, object_id)
        .expect("document read should work")
        .map(|document| {
            // The record as a client reads it: named by objectID.
            let mut record = document.to_json();
            let fields = record.as_object_mut().unwrap();
            fields.remove("_id");
            fields.insert("objectID".to_string(), document.id.clone().into());
            record
        })
}

const PARTIAL_PRIMARY: &str = "partial_primary";
const PARTIAL_REPLICA: &str = "partial_primary_std";

fn five_field_record(c: &str) -> Value {
    json!({"objectID": "rec", "a": "a0", "b": "b0", "c": c, "d": "d0", "e": "e0"})
}

async fn seed_partial_update_indexes(state: &Arc<AppState>) {
    configure_standard_replicas(
        state,
        PARTIAL_PRIMARY,
        &[PARTIAL_REPLICA],
        IndexSettings::default(),
    );
    post_record(state, PARTIAL_PRIMARY, five_field_record("c0")).await;
    wait_until_idle(&state.manager, &[PARTIAL_PRIMARY, PARTIAL_REPLICA]).await;
    for index in [PARTIAL_PRIMARY, PARTIAL_REPLICA] {
        assert_eq!(
            record_json(&state.manager, index, "rec"),
            Some(five_field_record("c0")),
            "{index} must hold the seeded record"
        );
    }
}

async fn send_partial_update(
    state: &Arc<AppState>,
    create_if_not_exists: Option<bool>,
) -> axum::response::Response {
    let body = json!({"c": "c1"}).as_object().unwrap().clone();
    match partial_update_object(
        State(Arc::clone(state)),
        Path((PARTIAL_PRIMARY.to_string(), "rec".to_string())),
        Query(PartialUpdateParams {
            create_if_not_exists,
        }),
        Json(body),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn assert_partial_copies(state: &Arc<AppState>, expected_c: &str, context: &str) {
    for index in [PARTIAL_PRIMARY, PARTIAL_REPLICA] {
        assert_eq!(
            record_json(&state.manager, index, "rec"),
            Some(five_field_record(expected_c)),
            "{context}: {index} must hold the whole record with c={expected_c}"
        );
    }
}

/// Test 1: a partial update cut while it waits for a commit, then repeated,
/// leaves the primary and its standard replica with all five fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_update_cut_then_repeated_keeps_every_field_on_every_copy() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    for (cut_at, create_if_not_exists) in [
        (PARTIAL_PRIMARY, None),
        (PARTIAL_REPLICA, None),
        (PARTIAL_PRIMARY, Some(false)),
        (PARTIAL_REPLICA, Some(false)),
    ] {
        let context = format!("cut at {cut_at}, createIfNotExists={create_if_not_exists:?}");
        let tmp = TempDir::new().expect("tempdir should create");
        let state = make_state(&tmp);
        seed_partial_update_indexes(&state).await;

        let (hook, entered, release) = hold_commits(&state.manager, cut_at);
        let request = tokio::spawn({
            let state = Arc::clone(&state);
            async move { send_partial_update(&state, create_if_not_exists).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap_or_else(|_| panic!("{context}: the request must reach a held commit"));
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled(), "{context}");
        drop(release);
        drop(hook);
        wait_until_idle(&state.manager, &[PARTIAL_PRIMARY, PARTIAL_REPLICA]).await;

        let response = send_partial_update(&state, create_if_not_exists).await;
        assert_eq!(response.status(), StatusCode::OK, "{context}: the repeat");
        wait_until_idle(&state.manager, &[PARTIAL_PRIMARY, PARTIAL_REPLICA]).await;
        assert_partial_copies(&state, "c1", &context);
    }
}

/// Test 2: a partial update whose replica refuses answers an error and leaves
/// every copy holding a whole record; a repeat once the replica accepts
/// leaves both with the new value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_update_refused_by_its_replica_leaves_whole_records() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    seed_partial_update_indexes(&state).await;

    let (hook, release) = refuse_writes(&state.manager, PARTIAL_REPLICA).await;
    let response = send_partial_update(&state, None).await;
    assert!(
        !response.status().is_success(),
        "a refused replica write must not answer {}",
        response.status()
    );
    for index in [PARTIAL_PRIMARY, PARTIAL_REPLICA] {
        let record = record_json(&state.manager, index, "rec")
            .unwrap_or_else(|| panic!("{index} must still hold the record"));
        assert!(
            record == five_field_record("c0") || record == five_field_record("c1"),
            "{index} must hold a whole record, got {record}"
        );
    }

    drop(release);
    drop(hook);
    wait_until_idle(&state.manager, &[PARTIAL_PRIMARY, PARTIAL_REPLICA]).await;
    let response = send_partial_update(&state, None).await;
    assert_eq!(response.status(), StatusCode::OK, "the repeat");
    assert_partial_copies(&state, "c1", "repeat after the replica accepts");
}

/// Test 3: a partial update of a non-vector field keeps the record's
/// user-provided vector, and a vector search resolves the hit to the
/// rewritten record by its objectID.
#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_update_of_a_non_vector_field_keeps_the_user_provided_vector() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    let index = "partial_vectors";
    configure_standard_replicas(
        &state,
        index,
        &[],
        IndexSettings {
            embedders: Some(std::collections::HashMap::from([(
                "emb".to_string(),
                json!({"source": "userProvided", "dimensions": 3}),
            )])),
            ..Default::default()
        },
    );
    post_record(
        &state,
        index,
        json!({"objectID": "rec", "title": "old", "_vectors": {"emb": [1.0, 0.0, 0.0]}}),
    )
    .await;
    post_record(
        &state,
        index,
        json!({"objectID": "other", "title": "other", "_vectors": {"emb": [0.0, 1.0, 0.0]}}),
    )
    .await;

    let response = partial_update_object(
        State(Arc::clone(&state)),
        Path((index.to_string(), "rec".to_string())),
        Query(PartialUpdateParams {
            create_if_not_exists: None,
        }),
        Json(json!({"title": "new"}).as_object().unwrap().clone()),
    )
    .await
    .expect("partial update should answer");
    assert_eq!(response.status(), StatusCode::OK);
    wait_until_idle(&state.manager, &[index]).await;

    let vectors = state
        .manager
        .get_vector_index(index)
        .expect("the index must keep its vector index");
    let hits = vectors
        .read()
        .unwrap()
        .search(&[1.0, 0.0, 0.0], 1)
        .expect("vector search should run");
    let hit = hits.first().expect("the vector search must find a record");
    assert_eq!(hit.doc_id, "rec", "the nearest record must still be rec");
    let record = record_json(&state.manager, index, &hit.doc_id)
        .expect("the hit must resolve to a record by its objectID");
    assert_eq!(record["title"], "new");
}

const DBQ_PRIMARY: &str = "dbq_primary";
const DBQ_REPLICA_1: &str = "dbq_primary_r1";
const DBQ_REPLICA_2: &str = "dbq_primary_r2";
const DBQ_COPIES: [&str; 3] = [DBQ_PRIMARY, DBQ_REPLICA_1, DBQ_REPLICA_2];
const DBQ_MATCHING: [&str; 2] = ["drop-1", "drop-2"];

async fn seed_delete_by_indexes(state: &Arc<AppState>) {
    configure_standard_replicas(
        state,
        DBQ_PRIMARY,
        &[DBQ_REPLICA_1, DBQ_REPLICA_2],
        IndexSettings {
            attributes_for_faceting: vec!["kind".to_string()],
            ..Default::default()
        },
    );
    for (object_id, kind) in [("drop-1", "drop"), ("drop-2", "drop"), ("keep-1", "keep")] {
        post_record(
            state,
            DBQ_PRIMARY,
            json!({"objectID": object_id, "kind": kind}),
        )
        .await;
    }
    wait_until_idle(&state.manager, &DBQ_COPIES).await;
    for index in DBQ_COPIES {
        for object_id in ["drop-1", "drop-2", "keep-1"] {
            assert!(
                record_json(&state.manager, index, object_id).is_some(),
                "{index} must hold {object_id} before the delete-by"
            );
        }
    }
}

async fn send_delete_by(state: &Arc<AppState>, filters: &str) -> axum::response::Response {
    match delete_by_query(
        State(Arc::clone(state)),
        Path(DBQ_PRIMARY.to_string()),
        Ok(Json(DeleteByQueryRequest {
            filters: Some(filters.to_string()),
            ..Default::default()
        })),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn assert_no_copy_holds_a_match(state: &Arc<AppState>, context: &str) {
    for index in DBQ_COPIES {
        for object_id in DBQ_MATCHING {
            assert!(
                record_json(&state.manager, index, object_id).is_none(),
                "{context}: {index} must not hold {object_id}"
            );
        }
        assert!(
            record_json(&state.manager, index, "keep-1").is_some(),
            "{context}: {index} must keep the record the filter does not match"
        );
    }
}

/// Test 4: a delete-by cut while it waits for each commit in turn, then
/// repeated, leaves no copy with a matching record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_by_cut_at_each_commit_then_repeated_clears_every_copy() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    for cut_at in DBQ_COPIES {
        let context = format!("cut at {cut_at}");
        let tmp = TempDir::new().expect("tempdir should create");
        let state = make_state(&tmp);
        seed_delete_by_indexes(&state).await;

        let (hook, entered, release) = hold_commits(&state.manager, cut_at);
        let request = tokio::spawn({
            let state = Arc::clone(&state);
            async move { send_delete_by(&state, "kind:drop").await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap_or_else(|_| panic!("{context}: the request must reach a held commit"));
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled(), "{context}");
        drop(release);
        drop(hook);
        wait_until_idle(&state.manager, &DBQ_COPIES).await;

        let response = send_delete_by(&state, "kind:drop").await;
        assert_eq!(response.status(), StatusCode::OK, "{context}: the repeat");
        wait_until_idle(&state.manager, &DBQ_COPIES).await;
        assert_no_copy_holds_a_match(&state, &context);
    }
}

/// Test 4: when the second replica refuses, the delete-by answers its error
/// and the primary still holds the records; a repeat once it accepts leaves
/// no copy with a matching record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_by_refused_by_a_replica_keeps_the_primary_for_the_repeat() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    seed_delete_by_indexes(&state).await;

    let (hook, release) = refuse_writes(&state.manager, DBQ_REPLICA_2).await;
    let response = send_delete_by(&state, "kind:drop").await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the refusing replica's status"
    );
    for object_id in DBQ_MATCHING {
        assert!(
            record_json(&state.manager, DBQ_PRIMARY, object_id).is_some(),
            "the primary must still hold {object_id}"
        );
    }

    drop(release);
    drop(hook);
    wait_until_idle(&state.manager, &DBQ_COPIES).await;
    let response = send_delete_by(&state, "kind:drop").await;
    assert_eq!(response.status(), StatusCode::OK, "the repeat");
    wait_until_idle(&state.manager, &DBQ_COPIES).await;
    assert_no_copy_holds_a_match(&state, "repeat after the replica accepts");
}

/// Test 4: an uncut delete-by answers 200 with a task id and deletes the
/// matching ids from every copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_by_not_cut_answers_200_and_clears_every_copy() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    seed_delete_by_indexes(&state).await;

    let response = send_delete_by(&state, "kind:drop").await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = response_json(response).await;
    extract_numeric_task_id(&payload, "delete-by");
    let stamp = payload["updatedAt"]
        .as_str()
        .expect("delete-by requires updatedAt");
    chrono::DateTime::parse_from_rfc3339(stamp).expect("valid delete-by timestamp");
    wait_until_idle(&state.manager, &DBQ_COPIES).await;
    assert_no_copy_holds_a_match(&state, "uncut delete-by");
}

/// Test 5: a delete-by that matches nothing answers a finished no-op task and
/// queues no write on any copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_by_matching_nothing_answers_a_noop_and_queues_no_write() {
    let _durable_timeout_override = set_default_durable_timeout_env_for_test();
    let tmp = TempDir::new().expect("tempdir should create");
    let state = make_state(&tmp);
    seed_delete_by_indexes(&state).await;
    let before: Vec<HashSet<String>> = DBQ_COPIES
        .iter()
        .map(|index| tenant_string_task_ids_for_test(&state.manager, index))
        .collect();

    let response = send_delete_by(&state, "kind:absent").await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = response_json(response).await;
    let task_id = extract_numeric_task_id(&payload, "no-op delete-by");
    assert!(matches!(
        wait_for_task_terminal(&state.manager, task_id, Duration::from_secs(5)).await,
        TaskStatus::Succeeded
    ));

    let primary_new: Vec<_> = state
        .manager
        .tenant_tasks_snapshot_for_test(DBQ_PRIMARY)
        .into_iter()
        .filter(|task| !before[0].contains(&task.id))
        .collect();
    assert_eq!(primary_new.len(), 1, "only the no-op task: {primary_new:?}");
    assert_eq!(primary_new[0].numeric_id, task_id);
    for (index, before) in DBQ_COPIES.iter().zip(&before).skip(1) {
        assert_eq!(
            &tenant_string_task_ids_for_test(&state.manager, index),
            before,
            "{index} must get no write"
        );
    }
    for index in DBQ_COPIES {
        for object_id in ["drop-1", "drop-2", "keep-1"] {
            assert!(record_json(&state.manager, index, object_id).is_some());
        }
    }
}
