//! Real batch/history paths with gates at the work that spends their budget.
use super::*;
use crate::test_helpers::{body_json, EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{get, post},
    Router,
};
use flapjack::FlapjackError;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate};

type Gate = (Arc<Notify>, Arc<Notify>);
type GateKey = (PathBuf, String, usize);
static GATES: LazyLock<Mutex<BTreeMap<GateKey, Gate>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Copy)]
enum RefreshFault {
    Revoke,
    Storage,
    RemoveAlias,
}
static REFRESH_FAULTS: LazyLock<Mutex<BTreeMap<PathBuf, RefreshFault>>> =
    LazyLock::new(Mutex::default);

fn install_alias(state: &AppState) {
    use flapjack::index::settings::IndexSettings;
    let child = IndexSettings {
        primary: Some("docs".into()),
        ..Default::default()
    };
    let parent = IndexSettings {
        replicas: Some(vec!["refresh-view".into()]),
        ha_replica_settings: Some(BTreeMap::from([("refresh-view".into(), child.clone())])),
        ..Default::default()
    };
    parent
        .save(state.manager.base_path.join("docs/settings.json"))
        .unwrap();
    std::fs::create_dir_all(state.manager.base_path.join("refresh-view")).unwrap();
    child
        .save(state.manager.base_path.join("refresh-view/settings.json"))
        .unwrap();
    assert_eq!(
        state
            .manager
            .ha_replica_primary("refresh-view")
            .unwrap()
            .as_deref(),
        Some("docs")
    );
}

pub(super) fn after_refresh(state: &AppState, primary: &str) -> Option<FlapjackError> {
    match REFRESH_FAULTS
        .lock()
        .unwrap()
        .remove(&state.manager.base_path)
    {
        Some(RefreshFault::Revoke) => {
            let log = state.manager.ha_log().unwrap();
            assert!(
                log.admit(primary).is_ok(),
                "fixture must revoke live writer admission"
            );
            log.index_context(primary)
                .unwrap()
                .fail("revoked after refreshed lookup");
            assert!(log.admit(primary).is_err());
        }
        Some(RefreshFault::Storage) => {
            return Some(FlapjackError::Io(
                "injected refreshed storage failure".into(),
            ))
        }
        Some(RefreshFault::RemoveAlias) => {
            use flapjack::index::settings::IndexSettings;
            let path = state.manager.base_path.join("docs/settings.json");
            let mut parent = IndexSettings::load(&path).unwrap();
            parent.replicas = Some(vec![]);
            parent.ha_replica_settings = None;
            parent.save(path).unwrap();
            assert!(matches!(
                state.manager.ha_replica_primary("refresh-view"),
                Err(FlapjackError::TenantNotFound(_))
            ));
        }
        None => {}
    }
    None
}

fn gate(state: &AppState, operation: &str, pass: usize) -> Gate {
    let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    GATES.lock().unwrap().insert(
        (state.manager.base_path.clone(), operation.into(), pass),
        gate.clone(),
    );
    gate
}

pub(super) async fn at(state: &AppState, operation: &str, pass: usize) {
    let gate =
        GATES
            .lock()
            .unwrap()
            .remove(&(state.manager.base_path.clone(), operation.into(), pass));
    if let Some((arrived, release)) = gate {
        let released = release.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        arrived.notify_one();
        released.await;
    }
}

async fn fixture(
    writer: bool,
) -> (
    tempfile::TempDir,
    MockServer,
    Arc<AppState>,
    Vec<EnvVarRestoreGuard>,
) {
    let server = MockServer::start().await;
    let objects = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    Mock::given(wiremock::matchers::any()).respond_with(move |request: &wiremock::Request| {
        let query: BTreeMap<_,_> = request.url.query_pairs().into_owned().collect();
        let key = request.url.path().trim_start_matches("/frontier/").to_owned();
        let mut objects = objects.lock().unwrap();
        if request.method.as_str()=="GET" && query.contains_key("list-type") {
            let prefix=query.get("prefix").map(String::as_str).unwrap_or("");
            let after=query.get("start-after").map(String::as_str).unwrap_or("");
            let contents:String=objects.keys().filter(|k| k.starts_with(prefix)&&k.as_str()>after)
                .map(|k|format!("<Contents><Key>{k}</Key><Size>1</Size><LastModified>2026-12-12T00:00:00Z</LastModified></Contents>")).collect();
            return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>frontier</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
        }
        match request.method.as_str() {
            "PUT" if objects.contains_key(&key)=>ResponseTemplate::new(412),
            "PUT"=>{objects.insert(key,request.body.clone());ResponseTemplate::new(200)},
            "GET"=>objects.get(&key).map(|b|ResponseTemplate::new(200).set_body_bytes(b.clone())).unwrap_or_else(||ResponseTemplate::new(404)),
            _=>ResponseTemplate::new(405),
        }
    }).mount(&server).await;
    let endpoint = server.uri();
    let vars = [
        ("FLAPJACK_HA_S3_LOG", "1"),
        ("FLAPJACK_S3_BUCKET", "frontier"),
        ("FLAPJACK_S3_REGION", "us-east-1"),
        ("FLAPJACK_S3_ENDPOINT", endpoint.as_str()),
        ("AWS_ACCESS_KEY_ID", "local-test"),
        ("AWS_SECRET_ACCESS_KEY", "local-test"),
        (
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"docs":"frontier-docs"}"#,
        ),
        ("FLAPJACK_HA_S3_PREFIX", ""),
        ("FLAPJACK_HA_POLL_INTERVAL_MS", "60000"),
    ]
    .into_iter()
    .map(|(n, v)| EnvVarRestoreGuard::set(n, v))
    .collect();
    let root = tempfile::tempdir().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("docs").unwrap();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.ack_timeout = Duration::from_secs(5);
    state.manager.enable_ha_log(config).await.unwrap();
    if writer {
        assert!(state
            .manager
            .ha_log()
            .unwrap()
            .promote(&state.manager, "docs", 1)
            .await
            .unwrap());
    }
    (root, server, state, vars)
}

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/objects", post(objects::get_objects))
        .route("/object/:index/:id", get(objects::get_object))
        .route("/task/:index/:id", get(tasks::get_task_for_index))
        .with_state(state)
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_writer_batch_outlives_follower_budget_without_refusal() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _server, state, _vars) = fixture(true).await;
    let document =
        flapjack::Document::from_json(&json!({"objectID":"slow","value":"present"})).unwrap();
    let task = state
        .manager
        .add_documents_durable("docs", vec![document])
        .await
        .unwrap();
    state
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap();
    assert!(
        state
            .manager
            .wait_for_pending_tasks(Duration::from_secs(5))
            .await
    );
    let (arrived, release) = gate(&state, "slow", 0);
    let request = tokio::spawn(
        app(state.clone()).oneshot(
            Request::builder()
                .method("POST")
                .uri("/objects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"requests":[
            {"indexName":"docs","objectID":"missing-before"},
            {"indexName":"docs","objectID":"slow"},
            {"indexName":"docs","objectID":"missing-after"}]})
                    .to_string(),
                ))
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(state.manager.ha_log().unwrap().admit("docs").is_ok());
    release.notify_one();
    let response = request.await.unwrap().unwrap();
    let status = response.status();
    let body = body_json(response).await;
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["results"],
        json!([null,{"objectID":"slow","value":"present"},null])
    );
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_task_first_history_wait_spends_the_100ms_budget() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _server, state, _vars) = fixture(false).await;
    let (arrived, release) = gate(&state, "history", 0);
    let request = tokio::spawn(
        app(state.clone()).oneshot(
            Request::builder()
                .uri("/task/docs/42")
                .body(Body::empty())
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(101)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let expired = request.is_finished();
    release.notify_one();
    tokio::time::resume();
    let response = request.await.unwrap().unwrap();
    let status = response.status();
    let retry = response.headers().get("retry-after").cloned();
    state.manager.graceful_shutdown().await;
    assert!(
        expired,
        "historical wait escaped the total100ms deadline (500ms mutation must fail)"
    );
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry.unwrap(), "1");
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_empty_index_miss_storm_has_one_probe_in_flight() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, server, state, _vars) = fixture(false).await;
    let before = server.received_requests().await.unwrap().len();
    let started = std::time::Instant::now();
    let mut clients = Vec::new();
    for _ in 0..8 {
        let app = app(state.clone());
        clients.push(tokio::spawn(async move {
            let mut completed = 0;
            let mut proved = 0;
            while started.elapsed() < Duration::from_secs(1) {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri("/object/docs/absent")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                match response.status() {
                    StatusCode::NOT_FOUND => proved += 1,
                    StatusCode::SERVICE_UNAVAILABLE => {
                        assert_eq!(response.headers()["retry-after"], "1")
                    }
                    status => panic!("unexpected miss status{status}"),
                }
                completed += 1;
            }
            (completed, proved)
        }));
    }
    let mut completed = 0;
    let mut proved = 0;
    for client in clients {
        let (c, p) = client.await.unwrap();
        completed += c;
        proved += p;
    }
    let elapsed = started.elapsed();
    let requests = server.received_requests().await.unwrap();
    let requests = &requests[before..];
    let calls = requests.len();
    state.manager.graceful_shutdown().await;
    assert!(
        completed >= 8 && proved > 0,
        "storm must contain real successful fresh absence proofs"
    );
    assert_eq!(
        completed, proved,
        "healthy cohorts must not be refused by a cooldown"
    );
    assert_eq!(
        calls % 2,
        0,
        "every empty-prefix proof is two LISTs without a failed GET"
    );
    // Inspect actual wire ordering under eight competing clients. Independent
    // probes must never interleave or issue parallel listing cohorts.
    for probe in requests.chunks_exact(2) {
        assert!(probe.iter().all(|request| request.method.as_str() == "GET"
            && request
                .url
                .query_pairs()
                .any(|(key, value)| key == "list-type" && value == "2")));
        let prefix = |n: usize| {
            probe[n]
                .url
                .query_pairs()
                .find(|(k, _)| k == "prefix")
                .unwrap()
                .1
                .into_owned()
        };
        assert_eq!(prefix(0), "log/frontier-docs/");
        assert_eq!(prefix(1), "snapshots/frontier-docs/");
    }
    println!("READ_FRONTIER_STORM clients=8 requests={completed} calls={calls} elapsed_seconds={:.6} logical_calls_per_second={:.3}",elapsed.as_secs_f64(),calls as f64/elapsed.as_secs_f64());
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_healthy_back_to_back_misses_do_not_wait_for_a_cooldown() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _server, state, _vars) = fixture(false).await;
    let mut statuses = Vec::new();
    for _ in 0..8 {
        let response = app(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/object/docs/absent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        statuses.push(response.status());
    }
    state.manager.graceful_shutdown().await;
    assert_eq!(statuses, vec![StatusCode::NOT_FOUND; 8]);
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_unresolved_view_task_stays_pending_without_an_absence_claim() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, server, state, _vars) = fixture(false).await;
    let before = server.received_requests().await.unwrap().len();
    let response = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/task/price-a/42")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    let after = server.received_requests().await.unwrap().len();
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"status":"notPublished","pendingTask":true}));
    assert_eq!(
        before, after,
        "unknown task scope must not fan out to registered indexes"
    );
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_round2_writer_history_outlives_follower_deadline() {
    use axum::response::IntoResponse;
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _server, state, _vars) = fixture(true).await;
    let document =
        flapjack::Document::from_json(&json!({"objectID":"retained","value":"saved"})).unwrap();
    let task = state
        .manager
        .add_documents_durable("docs", vec![document])
        .await
        .unwrap();
    state
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap();
    assert!(
        state
            .manager
            .wait_for_pending_tasks(Duration::from_secs(5))
            .await
    );
    // Enter the actual retained-history path directly, as after memory eviction.
    let (arrived, release) = gate(&state, "history", 0);
    let lookup = {
        let state = state.clone();
        tokio::spawn(async move {
            tasks::ha_client_task_after_restart(&state, "docs", task.numeric_id.to_string())
                .await
                .into_response()
        })
    };
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(151)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let prematurely_finished = lookup.is_finished();
    release.notify_one();
    tokio::time::resume();
    let reply = lookup.await.unwrap();
    let code = reply.status();
    let body = body_json(reply).await;
    state.manager.graceful_shutdown().await;
    assert!(
        !prematurely_finished,
        "admitted writer history inherited the follower deadline"
    );
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "published");
    assert_eq!(body["pendingTask"], false);
}

async fn promotion_overlaps_lookup(operation: &str, multi: bool) {
    promotion_overlap_case(operation, multi, None).await;
}

async fn promotion_overlap_case(operation: &str, multi: bool, fault: Option<RefreshFault>) {
    let (_root, _server, follower, _vars) = fixture(false).await;
    let (_writer_root, writer, expected) = promotion_source().await;
    assert!(
        follower
            .manager
            .get_document("docs", "promotion-visible")
            .unwrap()
            .is_none(),
        "fixture must retain a stale local miss before promotion"
    );
    let alias = matches!(fault, Some(RefreshFault::RemoveAlias));
    if alias {
        install_alias(&follower);
    }
    let index = if alias { "refresh-view" } else { "docs" };
    let (arrived, release) = gate(&follower, operation, 0);
    let request = promotion_read_request(index, multi);
    let lookup = tokio::spawn(app(follower.clone()).oneshot(request));
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    promote_and_assert_document(&follower, &expected).await;
    if let Some(fault) = fault {
        REFRESH_FAULTS
            .lock()
            .unwrap()
            .insert(follower.manager.base_path.clone(), fault);
    }
    release.notify_one();
    let response = lookup.await.unwrap().unwrap();
    let code = response.status();
    let retry = response.headers().get("retry-after").cloned();
    let body = body_json(response).await;
    // The next request must follow main's unresolved-name path: no hold is set.
    let next = if alias {
        let response = app(follower.clone())
            .oneshot(promotion_read_request(index, multi))
            .await
            .unwrap();
        Some((response.status(), body_json(response).await))
    } else {
        None
    };
    writer.manager.graceful_shutdown().await;
    follower.manager.graceful_shutdown().await;
    assert_promotion_reply(code, retry, body, multi, expected, fault.is_some());
    if let Some((status, body)) = next {
        assert_removed_alias_reply(status, body, multi);
    }
}

async fn promotion_source() -> (tempfile::TempDir, Arc<AppState>, serde_json::Value) {
    let writer_root = tempfile::tempdir().unwrap();
    let writer = TestStateBuilder::new(&writer_root).build_shared();
    writer.manager.create_tenant("docs").unwrap();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.ack_timeout = Duration::from_secs(5);
    writer.manager.enable_ha_log(config).await.unwrap();
    assert!(writer
        .manager
        .ha_log()
        .unwrap()
        .promote(&writer.manager, "docs", 1)
        .await
        .unwrap());
    let expected = json!({"objectID":"promotion-visible","value":"ACKed-before-promotion"});
    let document = flapjack::Document::from_json(&expected).unwrap();
    let task = writer
        .manager
        .add_documents_durable("docs", vec![document])
        .await
        .unwrap();
    writer
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap();
    assert!(
        writer
            .manager
            .wait_for_pending_tasks(Duration::from_secs(5))
            .await
    );
    (writer_root, writer, expected)
}

async fn promote_and_assert_document(follower: &Arc<AppState>, expected: &serde_json::Value) {
    assert!(follower
        .manager
        .ha_log()
        .unwrap()
        .promote(&follower.manager, "docs", 2)
        .await
        .unwrap());
    assert!(follower.manager.ha_log().unwrap().admit("docs").is_ok());
    assert_eq!(
        follower
            .manager
            .get_document("docs", "promotion-visible")
            .unwrap()
            .unwrap()
            .to_json(),
        flapjack::Document::from_json(expected).unwrap().to_json()
    );
}

fn promotion_read_request(index: &str, multi: bool) -> Request<Body> {
    if multi {
        Request::builder()
            .method("POST")
            .uri("/objects")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"requests":[{"indexName":index,"objectID":"promotion-visible"}]})
                    .to_string(),
            ))
            .unwrap()
    } else {
        Request::builder()
            .uri(format!("/object/{index}/promotion-visible"))
            .body(Body::empty())
            .unwrap()
    }
}

fn assert_promotion_reply(
    code: StatusCode,
    retry: Option<axum::http::HeaderValue>,
    body: serde_json::Value,
    multi: bool,
    expected: serde_json::Value,
    failed: bool,
) {
    if failed {
        assert_eq!(
            code,
            StatusCode::SERVICE_UNAVAILABLE,
            "post-proof failure became absence: {body}"
        );
        assert_eq!(
            retry.as_ref().map(|v| v.to_str().unwrap()),
            Some("1"),
            "refusal must carry Retry-After1"
        );
        assert!(
            body.get("results").is_none(),
            "refusal must not contain null records"
        );
        return;
    }
    assert_eq!(
        code,
        StatusCode::OK,
        "promotion blessed a stale miss: {body}"
    );
    assert_eq!(
        if multi {
            body["results"][0].clone()
        } else {
            body
        },
        expected
    );
}

fn assert_removed_alias_reply(status: StatusCode, body: serde_json::Value, multi: bool) {
    assert_eq!(
        status,
        if multi {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        },
        "mapping removal caused permanent refusal: {body}"
    );
    if multi {
        assert_eq!(body["results"], json!([null]));
    }
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_round2_promotion_after_lookup_refreshes_single() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlaps_lookup("first-object-lookup", false).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_round2_promotion_during_frontier_await_refreshes_single() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlaps_lookup("before-miss-frontier", false).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_round2_promotion_after_lookup_refreshes_multi() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlaps_lookup("first-object-lookup", true).await;
}
#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_round2_promotion_during_frontier_await_refreshes_multi() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlaps_lookup("before-miss-frontier", true).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_revoked_refresh_single_refuses_503() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case("first-object-lookup", false, Some(RefreshFault::Revoke)).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_revoked_refresh_multi_refuses_503_never_null() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case("first-object-lookup", true, Some(RefreshFault::Revoke)).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_post_proof_storage_single_refuses_503() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case("first-object-lookup", false, Some(RefreshFault::Storage)).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_post_proof_storage_multi_refuses_503() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case("first-object-lookup", true, Some(RefreshFault::Storage)).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_post_proof_removed_alias_single_refuses_503() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case(
        "first-object-lookup",
        false,
        Some(RefreshFault::RemoveAlias),
    )
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_post_proof_removed_alias_multi_refuses_503() {
    let _env = ENV_MUTEX.lock().unwrap();
    promotion_overlap_case("first-object-lookup", true, Some(RefreshFault::RemoveAlias)).await;
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn read_frontier_plain_miss_remains_404_and_null_with_one_proof_each() {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, server, state, _vars) = fixture(false).await;
    let before = server.received_requests().await.unwrap().len();
    let response = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/object/docs/plain-miss")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let single = response.status();
    let response = app(state.clone()).oneshot(Request::builder().method("POST").uri("/objects")
        .header("content-type", "application/json")
        .body(Body::from(json!({"requests":[{"indexName":"docs","objectID":"a"},{"indexName":"docs","objectID":"b"}]}).to_string())).unwrap()).await.unwrap();
    let batch = response.status();
    let body = body_json(response).await;
    let requests = server.received_requests().await.unwrap();
    let calls = &requests[before..];
    state.manager.graceful_shutdown().await;
    assert_eq!(single, StatusCode::NOT_FOUND);
    assert_eq!(batch, StatusCode::OK);
    assert_eq!(body["results"], json!([null, null]));
    assert_eq!(calls.len(), 4, "two fresh log-LIST/snapshot-LIST proofs");
    let order = ["log/frontier-docs/", "snapshots/frontier-docs/"];
    for (request, prefix) in calls.iter().zip(order.into_iter().cycle()) {
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        assert_eq!(request.method.as_str(), "GET");
        assert_eq!(query.get("list-type").map(String::as_str), Some("2"));
        assert_eq!(query.get("prefix").map(String::as_str), Some(prefix));
    }
}

enum RuleHistoryCase {
    SaveBeforeLookup,
    SaveBeforeRecheck,
    DeleteDuringMiss,
}

// A scheduled-out handler can resume with positive durable history after its
// miss deadline. Exercise both reads, including the fresh-frontier recheck.
#[tokio::test]
#[serial_test::serial]
async fn read_frontier_published_first_rule_survives_expired_miss_budget() {
    late_published_rule_history(RuleHistoryCase::SaveBeforeLookup, false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_published_first_rule_survives_expired_end_proof() {
    late_published_rule_history(RuleHistoryCase::SaveBeforeRecheck, false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_published_first_rule_still_refuses_held_registration() {
    late_published_rule_history(RuleHistoryCase::SaveBeforeRecheck, true).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_published_first_rule_initial_history_refuses_held_registration() {
    late_published_rule_history(RuleHistoryCase::SaveBeforeLookup, true).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_promoted_missing_rule_delete_published_during_initial_miss() {
    late_published_rule_history(RuleHistoryCase::DeleteDuringMiss, false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_resident_delete_refuses_held_registration() {
    late_published_rule_history(RuleHistoryCase::DeleteDuringMiss, true).await;
}

// A blocking task inhibits Tokio's automatic clock advancement during fixture
// I/O. Dropping the sender releases it, including on panic; the watchdog also
// releases it if a fixture stops making progress, allowing gate timeouts to fire.
fn freeze_history_clock() -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(10)));
    tokio::time::pause();
    release
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_unproven_history_past_deadline_refuses() {
    late_unproven_task_history(false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_unproven_frontier_history_past_deadline_refuses() {
    late_unproven_task_history(true).await;
}

#[allow(clippy::await_holding_lock)]
async fn late_unproven_task_history(after_frontier: bool) {
    let _env = ENV_MUTEX.lock().unwrap();
    let (_root, _server, state, _vars) = fixture(false).await;
    state
        .manager
        .ha_log()
        .unwrap()
        .read_task_frontier("docs", tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    let clock = freeze_history_clock();
    let before_history = tokio::time::Instant::now();
    let (arrived, release) = gate(&state, "task-history-ready", 0);
    let lookup = tokio::spawn(
        app(state.clone()).oneshot(
            Request::builder()
                .uri("/task/docs/42")
                .body(Body::empty())
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    let release = if after_frontier {
        let (arrived, next) = gate(&state, "task-frontier-history-ready", 0);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .unwrap();
        next
    } else {
        release
    };
    assert_eq!(tokio::time::Instant::now(), before_history);
    tokio::time::advance(Duration::from_millis(101)).await;
    release.notify_one();
    let response = lookup.await.unwrap().unwrap();
    tokio::time::resume();
    drop(clock);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_json(response).await.get("sourceSeq").is_none());
    state.manager.graceful_shutdown().await;
}

async fn caught_up_rule(state: &AppState, task: i64) -> u64 {
    use flapjack::index::ha_log::task_numbers::HaTaskRead;
    let log = state.manager.ha_log().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    log.read_task_frontier("docs", deadline).await.unwrap();
    assert!(log.wait_task_apply("docs", deadline).await);
    let read = log
        .client_task_after_restart(&state.manager, "docs", &task.to_string())
        .await;
    let HaTaskRead::Published(sequence) = read else {
        panic!("fixture lacks published first-rule history: {read:?}")
    };
    sequence
}

async fn empty_promoted_peer(
    root: &tempfile::TempDir,
) -> (Arc<AppState>, flapjack::index::ha_log::HaLogConfig) {
    let promoted = TestStateBuilder::new(root).build_shared();
    promoted.manager.create_tenant("docs").unwrap();
    let config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    promoted
        .manager
        .enable_ha_log(config.clone())
        .await
        .unwrap();
    assert!(promoted
        .manager
        .ha_log()
        .unwrap()
        .promote(&promoted.manager, "docs", 2)
        .await
        .unwrap());
    (promoted, config)
}

async fn save_first_rule(state: Arc<AppState>) -> i64 {
    let saved = Router::new()
        .route("/rules/:index/:id", axum::routing::put(rules::save_rule))
        .with_state(state)
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/rules/docs/first")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"objectID":"first","consequence":{"userData":{"first":true}}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    body_json(saved).await["taskID"].as_i64().unwrap()
}

async fn delete_missing_rule(state: Arc<AppState>) -> i64 {
    let deleted = Router::new()
        .route(
            "/rules/:index/:id",
            axum::routing::delete(rules::delete_rule),
        )
        .with_state(state)
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/rules/docs/missing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    body_json(deleted).await["taskID"].as_i64().unwrap()
}

fn assert_resident_delete(observer: &AppState, task: i64, sequence: u64) {
    let log = observer.manager.ha_log().unwrap();
    let resident = observer
        .manager
        .ha_client_task(Some("docs"), &task.to_string())
        .unwrap();
    assert_eq!(sequence, 1, "the delete must be the first source row");
    assert!(log.task_published(&resident).unwrap());
    assert_eq!(resident.ha_source_seq(), Some(sequence));
    assert!(!log.task_apply_pending("docs"));
    let proof = log
        .task_history_read_proof("docs", tokio::time::Instant::now())
        .unwrap();
    for wrong in [
        format!("0{task}"),
        format!("task_other_{task}"),
        (task - 1).to_string(),
    ] {
        assert_eq!(
            proof.try_resident_task_sequence(log, &observer.manager, &wrong),
            None
        );
    }
}

// Replay workers poll their own queued work with real timers. Keep those
// workers on a separate clock while the HTTP miss budget is frozen: runner
// scheduling and fixture APPLY waits must not spend that request's 100 ms.
struct RuleHistoryRuntime(Option<tokio::runtime::Runtime>);

impl Drop for RuleHistoryRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

async fn late_published_rule_history(case: RuleHistoryCase, hold_after_history: bool) {
    let (status, body, sequence) = rule_history_response(case, hold_after_history).await;
    assert_late_rule_reply(status, body, sequence, hold_after_history);
}

async fn prepare_rule_history(
    observer: &AppState,
    log: &flapjack::index::ha_log::HaLog,
    promoted: &Arc<AppState>,
    case: &RuleHistoryCase,
) -> (i64, u64) {
    use flapjack::index::ha_log::task_numbers::HaTaskRead;
    assert!(log.writer_read_proof("docs").is_none());
    // Join the initial empty probe before the rule write. The fixture's idle
    // poll is60s, so only the explicit frontier below can bring in that row.
    log.read_task_frontier("docs", tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    let task = match case {
        RuleHistoryCase::DeleteDuringMiss => delete_missing_rule(promoted.clone()).await,
        _ => save_first_rule(promoted.clone()).await,
    };
    let sequence = if matches!(case, RuleHistoryCase::SaveBeforeLookup) {
        caught_up_rule(observer, task).await
    } else {
        assert_eq!(
            log.client_task_after_restart(&observer.manager, "docs", &task.to_string())
                .await,
            HaTaskRead::NotPublished
        );
        0
    };
    observer.manager.evict_old_tasks("docs", 0);
    assert!(observer
        .manager
        .ha_client_task(Some("docs"), &task.to_string())
        .is_err());
    (task, sequence)
}

#[allow(clippy::await_holding_lock)]
async fn rule_history_response(
    case: RuleHistoryCase,
    hold_after_history: bool,
) -> (StatusCode, serde_json::Value, u64) {
    let _env = ENV_MUTEX.lock().unwrap();
    let native = RuleHistoryRuntime(Some(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap(),
    ));
    // Enter on this thread so the env fixture retains its lock ownership;
    // only the spawned native workers move to the independent runtime.
    let worker = native.0.as_ref().unwrap().enter();
    let (_original_root, _server, original, _vars) = fixture(true).await;
    let _promoted_root = tempfile::tempdir().unwrap();
    let (promoted, config) = empty_promoted_peer(&_promoted_root).await;
    let _observer_root = tempfile::tempdir().unwrap();
    let observer = TestStateBuilder::new(&_observer_root).build_shared();
    observer.manager.create_tenant("docs").unwrap();
    observer.manager.enable_ha_log(config).await.unwrap();
    drop(worker);
    let log = observer.manager.ha_log().unwrap();
    let (task, mut sequence) = prepare_rule_history(&observer, log, &promoted, &case).await;
    let clock = freeze_history_clock();
    let before_history = tokio::time::Instant::now();
    let (arrived, release) = gate(&observer, "task-history-ready", 0);
    let lookup = tokio::spawn(
        app(observer.clone()).oneshot(
            Request::builder()
                .uri(format!("/task/docs/{task}"))
                .body(Body::empty())
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    // Finish replay while the handler still holds its initial negative read.
    // Only the recheck case lets the handler start a second read before expiry.
    if matches!(case, RuleHistoryCase::DeleteDuringMiss) {
        sequence = caught_up_rule(&observer, task).await;
        assert_resident_delete(&observer, task, sequence);
    }
    let release = if matches!(case, RuleHistoryCase::SaveBeforeRecheck) {
        sequence = caught_up_rule(&observer, task).await;
        let (arrived, next) = gate(&observer, "task-frontier-history-ready", 0);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .unwrap();
        next
    } else {
        release
    };
    assert_eq!(tokio::time::Instant::now(), before_history);
    tokio::time::advance(Duration::from_millis(101)).await;
    if hold_after_history {
        log.index_context("docs")
            .unwrap()
            .fail("held after published history");
    }
    release.notify_one();
    let response = lookup.await.unwrap().unwrap();
    tokio::time::resume();
    drop(clock);
    let status = response.status();
    let body = body_json(response).await;
    observer.manager.graceful_shutdown().await;
    promoted.manager.graceful_shutdown().await;
    original.manager.graceful_shutdown().await;
    (status, body, sequence)
}

fn assert_late_rule_reply(status: StatusCode, body: serde_json::Value, sequence: u64, held: bool) {
    if held {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(
            body.get("sourceSeq").is_none(),
            "held registration published: {body}"
        );
        return;
    }
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "published");
    assert_eq!(body["pendingTask"], false);
    assert_eq!(body["sourceSeq"], sequence);
}
