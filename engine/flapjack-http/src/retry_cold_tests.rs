//! Real router waits and a genuinely blocked checkpoint read, not a delay in a mock loader.
use super::*;
use crate::test_helpers::{
    build_test_router_for_state, EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX,
};
use axum::{http::Method, Router};
use flapjack::index::ha_log::HaLogConfig;
use serde_json::{json, Value};

const BUDGET: Duration = Duration::from_secs(1);
const OBSERVE: Duration = Duration::from_millis(1500);

async fn fixture(root: &tempfile::TempDir) -> (Arc<AppState>, Router) {
    fixture_with_budget(root, BUDGET).await
}
async fn fixture_with_budget(
    root: &tempfile::TempDir,
    budget: Duration,
) -> (Arc<AppState>, Router) {
    let state = TestStateBuilder::at_path(root.path())
        .with_analytics()
        .build_shared();
    for index in ["docs", "fast"] {
        state.manager.create_tenant(index).unwrap();
    }
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.poll_interval = Duration::from_secs(3600);
    config.ack_timeout = budget;
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        &root.path().join("keys"),
        "cold-test-admin",
    ));
    let app = build_test_router_for_state(state.clone(), root, Some(keys), root.path());
    for index in ["docs", "fast"] {
        let response = send(
            &app,
            "/internal/ha/promote",
            None,
            json!({"tenant_id":index,"promotion_number":1}),
        )
        .await;
        assert_eq!(response.0, StatusCode::OK, "promotion: {:?}", response.1);
    }
    (state, app)
}
fn environment(endpoint: &str) -> Vec<EnvVarRestoreGuard> {
    vec![
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "0"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", endpoint),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "cold-retry"),
        EnvVarRestoreGuard::set(
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"docs":"cold-docs","fast":"cold-fast"}"#,
        ),
    ]
}
async fn send(app: &Router, path: &str, id: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut headers = vec![
        ("x-algolia-application-id", "flapjack"),
        ("x-algolia-api-key", "cold-test-admin"),
    ];
    if let Some(id) = id {
        headers.push(("request-id", id));
    }
    let response = crate::test_helpers::send_request_with_headers(
        app,
        Method::POST,
        path,
        Some(body),
        &headers,
        None,
    )
    .await;
    let status = response.status();
    (status, crate::test_helpers::body_json(response).await)
}
fn save() -> Value {
    json!({"requests":[{"action":"addObject","body":{"objectID":"one","count":1}}]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_cold_key_wait_uses_the_request_deadline() {
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture(&root).await;
    let first = send(&app, "/1/indexes/docs/batch", Some("same"), save()).await;
    assert_eq!(first.0, StatusCode::OK);
    let cache = &state.idempotency_cache.retry_adoption.1;
    let key = cache
        .state
        .lock()
        .unwrap()
        .ledger
        .entries
        .keys()
        .next()
        .unwrap()
        .clone();
    let held = cache.gate(&key).unwrap().lock_owned().await;
    let started = tokio::time::Instant::now();
    let answer = tokio::time::timeout(
        OBSERVE,
        send(&app, "/1/indexes/docs/batch", Some("same"), save()),
    )
    .await;
    drop(held);
    let elapsed = started.elapsed();
    let retry = send(&app, "/1/indexes/docs/batch", Some("same"), save()).await;
    state.manager.graceful_shutdown().await;
    assert!(
        answer.is_ok(),
        "key wait escaped the one-second HA budget: {elapsed:?}"
    );
    assert_eq!(answer.unwrap().0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        retry, first,
        "a timed-out gate waiter must not admit another save"
    );
}

// The private hosted runners are Linux. A FIFO blocks the REAL Ledger::load
// read without replacing its implementation or adding a production test hook.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_cold_io_deadline_does_not_block_another_index() {
    use std::{fs::OpenOptions, io::Write};
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture(&root).await;
    let path = root.path().join("docs/ha-retry-results.json");
    assert!(std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    // O_RDWR owns both ends without waiting for the engine reader to open.
    let mut release = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let slow_app = app.clone();
    let slow = tokio::spawn(async move {
        tokio::time::timeout(
            OBSERVE,
            send(&slow_app, "/1/indexes/docs/batch", Some("cold"), save()),
        )
        .await
    });
    let opened = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let readers = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .filter(|target| target == &path)
                .count();
            if readers >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let fast = if opened.is_ok() {
        tokio::time::timeout(
            OBSERVE,
            send(&app, "/1/indexes/fast/batch", Some("independent"), save()),
        )
        .await
    } else {
        Err(
            tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
                .await
                .unwrap_err(),
        )
    };
    let slow = slow.await.unwrap();
    // Always release and join owned I/O before any assertion can panic.
    release
        .write_all(&serde_json::to_vec(&Ledger::default()).unwrap())
        .unwrap();
    drop(release);
    let released = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .all(|target| target != path)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    std::fs::remove_file(&path).unwrap();
    // A poisoned reopen distinguishes retained completion from rescanning after cancellation.
    std::fs::write(&path, b"must not reopen this checkpoint").unwrap();
    let warmed = tokio::time::timeout(
        OBSERVE,
        send(&app, "/1/indexes/docs/batch", Some("after-timeout"), save()),
    )
    .await;
    std::fs::write(&path, serde_json::to_vec(&Ledger::default()).unwrap()).unwrap();
    state.manager.graceful_shutdown().await;
    assert!(opened.is_ok(), "real checkpoint reader did not enter");
    assert!(
        released.is_ok(),
        "owned bootstrap read did not finish after release"
    );
    assert!(slow.is_ok(), "cold I/O escaped the one-second HA budget");
    assert_eq!(slow.unwrap().0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fast.is_ok(), "one cold index blocked an unrelated index");
    assert_eq!(fast.unwrap().0, StatusCode::OK);
    assert!(
        warmed.is_ok(),
        "completed bootstrap was discarded with its waiter"
    );
    assert_eq!(
        warmed.unwrap().0,
        StatusCode::OK,
        "completed bootstrap was rescanned"
    );
}

fn expired(key: usize) -> Record {
    let mut record = Record {
        index: "gone".into(),
        key: format!("{key:064x}"),
        fingerprint: "b".repeat(64),
        expires: now_ms() - 1,
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    };
    record.set_operations(&["large".repeat(1024)], &Default::default());
    record
}
#[test]
fn retry_cold_expired_captures_are_pruned_below_the_old_1024_threshold() {
    let mut runtime = Runtime::default();
    for n in 0..17 {
        let record = expired(n);
        runtime.ledger.insert(0, record.clone()).unwrap();
        runtime
            .pending
            .insert(record.key.clone(), Capture::new(record, None).unwrap());
    }
    runtime.ledger.prune();
    runtime.prune_pending();
    assert!(
        runtime.pending.is_empty(),
        "expired operation maps escaped ledger accounting"
    );
}
#[test]
fn retry_cold_idle_epochs_expire_with_their_last_retained_capture() {
    let mut runtime = Runtime::default();
    runtime
        .epochs
        .insert("gone".into(), (uuid::Uuid::new_v4(), 1));
    let record = expired(1);
    runtime
        .pending
        .insert(record.key.clone(), Capture::new(record, None).unwrap());
    runtime.prune_pending();
    assert!(
        runtime.epochs.is_empty(),
        "expired indexes retain epochs forever"
    );
}

#[test]
fn retry_cold_live_capture_is_charged_beside_its_ledger_record() {
    let mut runtime = Runtime::default();
    let mut record = expired(42);
    record.expires = now_ms() + RETENTION_MS;
    let cost = record.cost();
    assert!(runtime.retain_capture(Capture::new(record.clone(), None).unwrap()));
    assert!(runtime.bytes() >= 2 * cost);
    // Model a full aggregate without allocating two GiB of operation maps.
    runtime.ledger.bytes = MAX_BYTES - 2 * cost;
    let mut another = record;
    another.key = format!("{:064x}", 43);
    assert!(
        !runtime.capture_fits(&another),
        "live capture bypassed admission ceiling"
    );
}

struct HeldBody {
    input: tokio::sync::mpsc::Receiver<Result<axum::body::Bytes, std::io::Error>>,
    entered: Arc<tokio::sync::Notify>,
}
impl tokio_stream::Stream for HeldBody {
    type Item = Result<axum::body::Bytes, std::io::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.entered.notify_one();
        self.input.poll_recv(cx)
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_cold_body_consumption_is_inside_the_same_request_deadline() {
    use tower::ServiceExt;
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture(&root).await;
    let (release, input) = tokio::sync::mpsc::channel(1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let request = Request::builder()
        .method(Method::POST)
        .uri("/1/indexes/docs/batch")
        .header("content-type", "application/json")
        .header("x-algolia-application-id", "flapjack")
        .header("x-algolia-api-key", "cold-test-admin")
        .header("request-id", "body-deadline")
        .body(Body::from_stream(HeldBody {
            input,
            entered: entered.clone(),
        }))
        .unwrap();
    let mut response = tokio::spawn(app.oneshot(request));
    let body_polled = tokio::time::timeout(Duration::from_secs(3), entered.notified()).await;
    let early = tokio::time::timeout(OBSERVE, &mut response).await;
    let timely = early.ok().map(|reply| reply.unwrap().unwrap().status());
    // Release and join the real route even on the intended red path.
    let _ = release
        .send(Ok(axum::body::Bytes::from(save().to_string())))
        .await;
    drop(release);
    if timely.is_none() {
        response.await.unwrap().unwrap();
    }
    let absent = state.manager.get_document("docs", "one").unwrap().is_none();
    state.manager.graceful_shutdown().await;
    drop(guards);
    drop(_env);
    assert!(
        body_polled.is_ok(),
        "the production body reader was not reached"
    );
    assert_eq!(
        timely,
        Some(StatusCode::SERVICE_UNAVAILABLE),
        "protected body escaped the original HA deadline"
    );
    assert!(absent, "a body arriving after the deadline admitted a save");
}

#[test]
fn retry_cold_cached_receipt_keeps_its_evicted_accounting_witness() {
    let mut record = expired(90);
    record.expires = now_ms() + RETENTION_MS;
    let capture = Capture::new(record.clone(), None).unwrap();
    let mut runtime = Runtime::default();
    assert!(runtime.retain_capture(capture.clone()));
    let mut restored = Ledger::default();
    restored.insert(7, record.clone()).unwrap();
    let epoch = (uuid::Uuid::new_v4(), 1);
    assert!(runtime.merge_loaded("gone", &record.key, epoch, true, restored));
    assert!(Arc::ptr_eq(
        runtime.pending.get(&record.key).unwrap(),
        &capture
    ));
    assert!(runtime.bytes() >= runtime.ledger.bytes + capture.record.cost());
    assert!(capture.account_once());
    assert!(!runtime.pending.get(&record.key).unwrap().account_once());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_promotion_of_a_preserves_b_pending_capture() {
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture(&root).await;
    let mut captures = Vec::new();
    for (index, key) in [("docs", 91), ("fast", 92)] {
        let context = state
            .manager
            .ha_log()
            .unwrap()
            .index_context(index)
            .unwrap();
        let mut record = expired(key);
        record.index = index.into();
        record.expires = now_ms() + RETENTION_MS;
        record.generated = Some(Vec::new());
        record.set_operations(&["one".into()], &Default::default());
        let capture = Capture::new(record, Some(context.generation())).unwrap();
        assert!(state
            .idempotency_cache
            .retry_adoption
            .1
            .state
            .lock()
            .unwrap()
            .retain_capture(capture.clone()));
        captures.push(capture);
    }
    // Repeat an already-confirmed promotion: B's generation never changes.
    let promotion = send(
        &app,
        "/internal/ha/promote",
        None,
        json!({"tenant_id":"docs","promotion_number":1}),
    )
    .await;
    assert_eq!(promotion.0, StatusCode::OK);
    let b = captures[1]
        .run(send(&app, "/1/indexes/fast/batch", None, save()))
        .await;
    let a = captures[0]
        .run(send(&app, "/1/indexes/docs/batch", None, save()))
        .await;
    let stored_b = state.manager.get_document("fast", "one").unwrap().is_some();
    let stored_a = state.manager.get_document("docs", "one").unwrap().is_some();
    state.manager.graceful_shutdown().await;
    assert_eq!(
        b.0,
        StatusCode::OK,
        "A promotion invalidated B's pending save: {:?}",
        b.1
    );
    assert!(stored_b && captures[1].task().is_some());
    assert_eq!(
        a.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "A's old capture must still refuse"
    );
    assert!(!stored_a && captures[0].task().is_none());
}

#[path = "retry_mode_promotion_tests.rs"]
mod mode_promotion;

// Linux only: these tests hold the real loader at a FIFO and read /proc.
#[cfg(target_os = "linux")]
#[path = "retry_bootstrap_pin_tests.rs"]
mod bootstrap_pin;
