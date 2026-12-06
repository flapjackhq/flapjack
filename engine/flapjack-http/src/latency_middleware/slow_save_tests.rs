use super::*;
use axum::{
    body::{to_bytes, Body},
    routing::post,
    Extension, Router,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;
use tracing::{
    field::{Field, Visit},
    Event, Subscriber,
};
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    Layer,
};

#[derive(Clone, Default)]
struct Capture(
    Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    Arc<tokio::sync::Notify>,
);
impl Capture {
    fn global() -> Self {
        static GLOBAL: std::sync::OnceLock<Capture> = std::sync::OnceLock::new();
        GLOBAL
            .get_or_init(|| {
                let capture = Self::default();
                tracing::subscriber::set_global_default(
                    tracing_subscriber::registry().with(capture.clone()),
                )
                .unwrap();
                capture
            })
            .clone()
    }
}

struct CancelSignal<F> {
    inner: Option<std::pin::Pin<Box<F>>>,
    gone: Arc<tokio::sync::Notify>,
}
impl<F: std::future::Future> std::future::Future for CancelSignal<F> {
    type Output = F::Output;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.inner.as_mut().unwrap().as_mut().poll(cx)
    }
}
impl<F> Drop for CancelSignal<F> {
    fn drop(&mut self) {
        // The request frame must have recorded cancellation before the test
        // releases its commit; notifying from an outer guard alone races Drop.
        self.inner.take();
        self.gone.notify_one();
    }
}
struct Fields(BTreeMap<String, String>);
impl Visit for Fields {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        self.0
            .insert(f.name().into(), format!("{v:?}").trim_matches('"').into());
    }
}
impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, e: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields(BTreeMap::new());
        e.record(&mut fields);
        if fields
            .0
            .get("message")
            .is_some_and(|s| s == "Slow document write")
        {
            self.0.lock().unwrap().push(fields.0);
            self.1.notify_one();
        }
    }
}

fn assert_accounted(event: &BTreeMap<String, String>) {
    let total = event["total_ms"].parse::<f64>().unwrap();
    let sum: f64 = event
        .iter()
        .filter(|(key, _)| key.ends_with("_ms") && key.as_str() != "total_ms")
        .map(|(_, value)| value.parse::<f64>().unwrap())
        .sum();
    if event.get("overlap").map(String::as_str) == Some("true") {
        assert!(
            sum > total,
            "overlap must retain the measured excess: {event:?}"
        );
        assert_eq!(event["unattributed_ms"].parse::<f64>().unwrap(), 0.0);
    } else {
        assert!(
            (sum - total).abs() <= 0.001,
            "phase sum {sum} differs from total {total}: {event:?}"
        );
    }
}

async fn save_with_commit_hold(delay: Duration) -> (Capture, serde_json::Value, String, usize) {
    save_at(delay, "POST", false).await
}

async fn save_at(
    delay: Duration,
    method: &str,
    fail: bool,
) -> (Capture, serde_json::Value, String, usize) {
    let root = tempfile::TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("timed").unwrap();
    let deleting = method == "DELETE";
    if deleting {
        let seed = state
            .manager
            .add_documents(
                "timed",
                vec![flapjack::types::Document::from_json(
                    &serde_json::json!({"objectID":"one", "title":"seeded"}),
                )
                .unwrap()],
            )
            .unwrap();
        state
            .manager
            .wait_for_write_durable(&seed.id)
            .await
            .unwrap();
        assert!(matches!(
            state.manager.get_task(&seed.id).unwrap().status,
            flapjack::types::TaskStatus::Succeeded
        ));
        assert!(state
            .manager
            .get_document("timed", "one")
            .unwrap()
            .is_some());
    }
    let hold = state.manager.set_before_tantivy_commit_hook_for_test(
        "timed",
        Arc::new(move |_| std::thread::sleep(delay)),
    );
    let failure = fail.then(|| {
        state
            .manager
            .fail_next_before_tantivy_commit_for_test("timed")
    });
    let captured = Capture::global();
    let app = Router::new()
        .route(
            "/1/indexes/:indexName",
            post(crate::handlers::objects::add_record_auto_id),
        )
        .route(
            "/1/indexes/:indexName/:objectID",
            axum::routing::put(crate::handlers::objects::put_object)
                .delete(crate::handlers::objects::delete_object),
        )
        .route(
            "/1/indexes/:indexName/batch",
            post(crate::handlers::objects::add_documents),
        )
        .with_state(state.clone())
        .layer(Extension(crate::auth::AuthenticatedAppId(
            "test-app".into(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.manager.clone(),
            move |axum::extract::State(_manager): axum::extract::State<
                Arc<flapjack::IndexManager>,
            >,
                  request: Request,
                  next: Next| async move {
                if delay.is_zero() {
                    // A below-threshold case independent of shared-host I/O.
                    // A separate assertion fixes the shipping threshold at one second.
                    observe_request_latency_inner(request, next, Duration::MAX).await
                } else {
                    observe_request_latency_inner(request, next, Duration::from_millis(50)).await
                }
            },
        ));
    let body = if deleting {
        ""
    } else {
        r#"{"objectID":"one","title":"private-record-body"}"#
    };
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(if method == "PUT" || deleting {
                    "/1/indexes/timed/one"
                } else if fail {
                    "/1/indexes/timed/batch"
                } else {
                    "/1/indexes/timed"
                })
                .header("content-type", "application/json")
                .header("content-length", body.len())
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let expected_status = if fail {
        StatusCode::INTERNAL_SERVER_ERROR
    } else if method == "POST" {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    assert_eq!(response.status(), expected_status);
    let payload: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    let task = state
        .manager
        .get_task(&payload["taskID"].to_string())
        .unwrap();
    if !fail {
        state
            .manager
            .wait_for_write_durable(&task.id)
            .await
            .unwrap();
    }
    assert_eq!(
        state
            .manager
            .get_document("timed", "one")
            .unwrap()
            .is_some(),
        !fail && !deleting
    );
    drop(failure);
    drop(hold);
    state.manager.graceful_shutdown().await;
    (captured, payload, task.id, body.len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_document_write_logs_its_task_and_held_commit_phase() {
    let (captured, _, task, bytes) = save_with_commit_hold(Duration::from_millis(150)).await;
    let events = captured.0.lock().unwrap();
    assert_eq!(
        events.len(),
        1,
        "one slow request must explain its phases: {events:?}"
    );
    let e = &events[0];
    assert_eq!(e["task_id"], task);
    assert_eq!(e["index"], "timed");
    assert_eq!(e["record_count"], "1");
    assert_eq!(e["request_bytes"], bytes.to_string());
    let commit: f64 = e["commit_ms"].parse().unwrap();
    assert!(commit >= 150.0, "named hold is part of the commit: {e:?}");
    for phase in [
        "writer_reopen_ms",
        "oplog_sync_ms",
        "publication_ms",
        "reader_reload_ms",
    ] {
        assert!(
            e[phase].parse::<f64>().unwrap() > 0.0,
            "executed phase must be retained: {phase}: {e:?}"
        );
    }
    assert_accounted(e);
    assert_eq!(e["client_gone"], "false");
    assert!(!format!("{e:?}").contains("private-record-body"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_document_write_emits_no_slow_line() {
    let (captured, _, _, _) = save_with_commit_hold(Duration::ZERO).await;
    let events = captured.0.lock().unwrap();
    assert!(
        events.is_empty(),
        "a below-threshold write must emit no slow line: {events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_put_reports_delete_and_save_and_answers_with_the_save_task() {
    let (captured, _, response_task, _) = save_at(Duration::from_millis(150), "PUT", false).await;
    let events = captured.0.lock().unwrap();
    assert_eq!(
        events.len(),
        2,
        "both PUT document tasks need phase lines: {events:?}"
    );
    assert_ne!(events[0]["task_id"], events[1]["task_id"]);
    assert!(events[1]["before_task_ms"].parse::<f64>().unwrap() >= 150.0);
    // PUT answers with its last write's own id (the save), not the delete's:
    // only the save's publication means the new record is visible.
    assert_ne!(events[0]["task_id"], response_task);
    assert_eq!(events[1]["task_id"], response_task);
    for event in events.iter() {
        assert_eq!(event["record_count"], "1");
        assert!(event["commit_ms"].parse::<f64>().unwrap() >= 150.0);
        assert_accounted(event);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_failed_commit_keeps_the_error_response_and_explains_the_task() {
    let (captured, _, task, _) = save_at(Duration::from_millis(150), "POST", true).await;
    let events = captured.0.lock().unwrap();
    assert_eq!(
        events.len(),
        1,
        "slow failures need their task phases: {events:?}"
    );
    assert_eq!(events[0]["task_id"], task);
    assert!(events[0]["commit_ms"].parse::<f64>().unwrap() >= 150.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_document_delete_uses_the_same_admission_timing_hook() {
    let (captured, _, response_task, _) =
        save_at(Duration::from_millis(150), "DELETE", false).await;
    let events = captured.0.lock().unwrap();
    assert_eq!(
        events.len(),
        1,
        "deleting a record needs the same slow summary: {events:?}"
    );
    // The response names the delete's own task, so the slow line and the
    // caller's waitForTask point at the same write.
    assert_eq!(events[0]["task_id"], response_task);
    assert_eq!(events[0]["record_count"], "1");
    assert_eq!(events[0]["request_bytes"], "0");
    assert!(events[0]["commit_ms"].parse::<f64>().unwrap() >= 150.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_tcp_write_logs_once_after_its_task_finishes() {
    use tokio::io::AsyncWriteExt;
    let root = tempfile::tempdir().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("abandoned").unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let in_commit = Arc::clone(&entered);
    let hold = Duration::from_millis(150);
    let released = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let release_commit = Arc::clone(&released);
    let _hold = state.manager.set_before_tantivy_commit_hook_for_test(
        "abandoned",
        Arc::new(move |_| {
            let started = std::time::Instant::now();
            in_commit.notify_one();
            let (lock, wake) = &*release_commit;
            let (released, timeout) = wake
                .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(30), |released| {
                    !*released
                })
                .unwrap();
            assert!(!timeout.timed_out() && *released);
            std::thread::sleep(hold.saturating_sub(started.elapsed()));
        }),
    );
    let gone = Arc::new(tokio::sync::Notify::new());
    let request_gone = Arc::clone(&gone);
    let captured = Capture::global();
    let tracker = Arc::new(WriteTiming {
        started: std::time::Instant::now(),
        validation: Mutex::new(None),
        tasks: Mutex::new(Vec::new()),
    });
    let request_tracker = Arc::clone(&tracker);
    let app = Router::new()
        .route(
            "/1/indexes/:indexName",
            post(crate::handlers::objects::add_record_auto_id),
        )
        .with_state(state.clone())
        .layer(Extension(crate::auth::AuthenticatedAppId(
            "test-app".into(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.manager.clone(),
            move |axum::extract::State(_manager): axum::extract::State<
                Arc<flapjack::IndexManager>,
            >,
                  request: Request,
                  next: Next| {
                let tracker = Arc::clone(&request_tracker);
                let gone = Arc::clone(&request_gone);
                async move {
                    CancelSignal {
                        inner: Some(Box::pin(WRITE_TIMING.scope(
                            tracker,
                            observe_request_latency_inner(request, next, Duration::from_millis(50)),
                        ))),
                        gone,
                    }
                    .await
                }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let body = r#"{"objectID":"one","title":"accepted"}"#;
    client.write_all(format!("POST /1/indexes/abandoned HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(hold / 3).await;
    drop(client);
    let cancelled = tokio::time::timeout(Duration::from_secs(10), gone.notified()).await;
    *released.0.lock().unwrap() = true;
    released.1.notify_one();
    cancelled.expect("hyper must drop the abandoned request before commit release");
    let task = tracker.tasks.lock().unwrap()[0].clone();
    state.manager.wait_for_write_durable(&task).await.unwrap();
    assert!(matches!(
        state.manager.get_task(&task).unwrap().status,
        flapjack::types::TaskStatus::Succeeded
    ));
    assert!(state
        .manager
        .get_document("abandoned", "one")
        .unwrap()
        .is_some());
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !captured.0.lock().unwrap().is_empty() {
                break;
            }
            captured.1.notified().await;
        }
    })
    .await;
    server.abort();
    let _ = server.await;
    state.manager.graceful_shutdown().await;
    assert!(
        result.is_ok(),
        "an abandoned accepted write needs its completed phase line: {:?}",
        captured.0.lock().unwrap()
    );
    let events = captured.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["task_id"], task);
    assert_eq!(events[0]["client_gone"], "true");
    assert!(events[0]["commit_ms"].parse::<f64>().unwrap() >= 150.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_batch_reports_each_slow_task_and_separates_before_task() {
    let root = tempfile::tempdir().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("timed").unwrap();
    state
        .manager
        .add_documents_durable(
            "timed",
            vec![
                flapjack::types::Document::from_json(&serde_json::json!({"objectID":"old"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let _hold = state.manager.set_before_tantivy_commit_hook_for_test(
        "timed",
        Arc::new(|_| std::thread::sleep(Duration::from_millis(150))),
    );
    let captured = Capture::global();
    let app = Router::new()
        .route(
            "/1/indexes/:indexName/batch",
            post(crate::handlers::objects::add_documents),
        )
        .with_state(state.clone())
        .layer(Extension(crate::auth::AuthenticatedAppId(
            "test-app".into(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.manager.clone(),
            |axum::extract::State(_manager): axum::extract::State<Arc<flapjack::IndexManager>>,
             request: Request,
             next: Next| async move {
                observe_request_latency_inner(request, next, Duration::from_millis(50)).await
            },
        ));
    let body = r#"{"requests":[{"action":"deleteObject","body":{"objectID":"old"}},{"action":"addObject","body":{"objectID":"new"}}]}"#;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/timed/batch")
                .header("content-type", "application/json")
                .header("content-length", body.len())
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    state
        .manager
        .wait_for_write_durable(&payload["taskID"].to_string())
        .await
        .unwrap();
    assert!(state
        .manager
        .get_document("timed", "old")
        .unwrap()
        .is_none());
    assert!(state
        .manager
        .get_document("timed", "new")
        .unwrap()
        .is_some());
    state.manager.graceful_shutdown().await;
    let events = captured.0.lock().unwrap();
    assert_eq!(
        events.len(),
        2,
        "delete and save each need their own task line: {events:?}"
    );
    assert_ne!(events[0]["task_id"], events[1]["task_id"]);
    assert!(events[1]["before_task_ms"].parse::<f64>().unwrap() >= 150.0);
    for event in events.iter() {
        assert!(event["commit_ms"].parse::<f64>().unwrap() >= 150.0);
        assert_eq!(event["client_gone"], "false");
        assert_accounted(event);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_index_batch_reports_each_slow_document_task() {
    let root = tempfile::tempdir().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
    let mut holds = Vec::new();
    for name in ["left", "right"] {
        state.manager.create_tenant(name).unwrap();
        holds.push(state.manager.set_before_tantivy_commit_hook_for_test(
            name,
            Arc::new(|_| std::thread::sleep(Duration::from_millis(150))),
        ));
    }
    let captured = Capture::global();
    let app = Router::new()
        .route(
            "/1/indexes/:indexName/batch",
            post(crate::handlers::objects::add_documents),
        )
        .with_state(state.clone())
        .layer(Extension(crate::auth::AuthenticatedAppId(
            "test-app".into(),
        )))
        .layer(axum::middleware::from_fn(
            |request: Request, next: Next| async move {
                observe_request_latency_inner(request, next, Duration::from_millis(50)).await
            },
        ));
    let body = r#"{"requests":[{"indexName":"left","action":"addObject","body":{"objectID":"one"}},{"indexName":"right","action":"addObject","body":{"objectID":"two"}}]}"#;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/*/batch")
                .header("content-type", "application/json")
                .header("content-length", body.len())
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    let ids = payload["taskID"]
        .as_object()
        .expect("one task id per index");
    assert_eq!(ids.len(), 2);
    for (name, object) in [("left", "one"), ("right", "two")] {
        state
            .manager
            .wait_for_write_durable(&ids[name].to_string())
            .await
            .unwrap();
        assert!(state.manager.get_document(name, object).unwrap().is_some());
    }
    drop(holds);
    state.manager.graceful_shutdown().await;
    let events = captured.0.lock().unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    let names: std::collections::BTreeSet<_> =
        events.iter().map(|event| event["index"].as_str()).collect();
    assert_eq!(names, std::collections::BTreeSet::from(["left", "right"]));
    for event in events.iter() {
        assert!(event["commit_ms"].parse::<f64>().unwrap() >= 150.0);
        assert_accounted(event);
    }
}
