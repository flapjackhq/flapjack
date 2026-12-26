use crate::{
    auth::{ApiKey, KeyStore},
    test_helpers::TestStateBuilder,
};
use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use flapjack::analytics::{
    schema::InsightEvent, AnalyticsCollector, AnalyticsConfig, AnalyticsQueryEngine,
};
use flapjack::personalization::{PersonalizationProfile, PersonalizationProfileStore};
use reqwest::Client;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;

const INTERNAL: &str = "/internal/user-token-deletion";
const ADMIN: &str = "internal-delete-test-admin";
const PREFIX_A: &str = "0123456789abcdef0123456789abcde0_";
const PREFIX_B: &str = "0123456789abcdef0123456789abcde1_";
fn index_a(name: &str) -> String {
    format!("{PREFIX_A}{name}")
}
fn index_b(name: &str) -> String {
    format!("{PREFIX_B}{name}")
}
fn check(prefix: &str) -> Value {
    json!({"operation":"check", "customerPrefix":prefix})
}
const PUBLIC: [&str; 3] = [
    "/1/usertokens/target",
    "/1/indexes/products/usertokens/target",
    "/1/profiles/target",
];
#[test]
fn internal_deletion_is_admin_only_and_not_a_published_customer_path() {
    assert_eq!(
        crate::auth::required_acl_for_route(&axum::http::Method::POST, INTERNAL),
        crate::auth::RouteAcl::Required("admin")
    );
    assert_ne!(
        INTERNAL,
        crate::api_profile::PAID_BETA_V1_DIRECT_SEARCH_PATH
    );
    for published in [
        crate::api_profile::is_paid_beta_v3_customer_path,
        crate::api_profile::is_paid_beta_v4_customer_path,
        crate::api_profile::is_paid_beta_v5_customer_path,
    ] {
        assert!(
            !published(INTERNAL),
            "internal deletion was published as a customer path"
        );
    }
}
struct Process {
    child: Child,
    root: TempDir,
    url: String,
    data: PathBuf,
    key: String,
    cutoff: i64,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(25))
        .build()
        .unwrap()
}
async fn marker(path: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("process did not reach deletion checkpoint");
}
async fn server(mode: &str) -> Process {
    let root = TempDir::new().unwrap();
    let name = format!(
        "{}::internal_deletion_process_child",
        module_path!().split_once("::").unwrap().1
    );
    let mut command = Command::new(std::env::current_exe().unwrap());
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("FLAPJACK_") || key.starts_with("AWS_"))
        {
            command.env_remove(key);
        }
    }
    let mut child = command
        .args(["--exact", &name, "--nocapture"])
        .env("INTERNAL_DELETE_PROCESS", root.path())
        .env("INTERNAL_DELETE_MODE", mode)
        .env("FLAPJACK_HA_S3_LOG", "1")
        .env("FLAPJACK_S3_BUCKET", "internal-delete-test")
        .env("FLAPJACK_S3_REGION", "us-east-1")
        .env("FLAPJACK_S3_ENDPOINT", "http://127.0.0.1:9")
        .env("AWS_ACCESS_KEY_ID", "synthetic")
        .env("AWS_SECRET_ACCESS_KEY", "synthetic")
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if let Ok(bytes) = std::fs::read(root.path().join("ready")) {
                break serde_json::from_slice::<Value>(&bytes).unwrap();
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "HA process exited before readiness"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("HA process did not start");
    Process {
        child,
        root,
        url: ready["url"].as_str().unwrap().to_owned(),
        data: PathBuf::from(ready["data"].as_str().unwrap()),
        key: ready["key"].as_str().unwrap().to_owned(),
        cutoff: ready["cutoff"].as_i64().unwrap(),
    }
}
async fn call(
    client: &Client,
    node: &Process,
    key: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = client
        .post(format!("{}{INTERNAL}", node.url))
        .header("x-algolia-application-id", "internal-test")
        .json(&body);
    if let Some(key) = key {
        request = request.header("x-algolia-api-key", key);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.json().await.unwrap())
}
fn apply(node: &Process) -> Value {
    json!({"operation":"apply","customerPrefix":PREFIX_A,"deletion":{"userToken":"target","indexes":[index_a("products")],"cutoffMs":node.cutoff}})
}
async fn snapshot(client: &Client, node: &Process) -> Value {
    client
        .get(format!("{}/fixture/status", node.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}
fn disk(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(disk(&path));
        } else {
            files.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    files
}
#[tokio::test]
async fn real_ha_check_admin_only_public_deletes_still_refuse_and_scope_validates_before_effects() {
    let node = server("normal").await;
    let client = client();
    let before = snapshot(&client, &node).await;
    let before_disk = disk(&node.data);
    for key in [None, Some(node.key.as_str())] {
        for body in [check(PREFIX_A), apply(&node)] {
            assert_eq!(
                call(&client, &node, key, body).await.0,
                StatusCode::FORBIDDEN,
                "customer and unauthenticated traffic must not reach the internal call"
            );
        }
    }
    let (status, body) = call(&client, &node, Some(ADMIN), check(PREFIX_A)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "HA Check must bypass only the internal scope guard: {body}"
    );
    let server_time = body["serverTimeMs"]
        .as_i64()
        .expect("Check must expose the receipt clock");
    assert!(server_time > 0);
    assert_eq!(
        body,
        json!({"protocol":1,"scope":"indexes","receiptTimeField":"received_at_ms","missingReceipt":"delete","profileDeletion":"unsupportedSharedProfile","indexes":[index_a("products")],"serverTimeMs":server_time})
    );
    for route in PUBLIC {
        let response = client
            .delete(format!("{}{route}", node.url))
            .header("x-algolia-application-id", "internal-test")
            .header("x-algolia-api-key", ADMIN)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "public deletion was opened in HA: {route}"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap()["message"],
            "This operation is not available on a high-availability index"
        );
    }
    for scope in [
        Value::Null,
        json!([]),
        json!([index_a("products"), "../other"]),
    ] {
        let mut body = apply(&node);
        body["deletion"]["indexes"] = scope;
        assert_eq!(
            call(&client, &node, Some(ADMIN), body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut no_scope = apply(&node);
    no_scope["deletion"]
        .as_object_mut()
        .unwrap()
        .remove("indexes");
    assert_eq!(
        call(&client, &node, Some(ADMIN), no_scope).await.0,
        StatusCode::BAD_REQUEST
    );
    for invalid in [
        json!({"userToken":"target","indexes":[index_a("products")]}),
        json!({"userToken":"target","indexes":"all","cutoffMs":node.cutoff}),
        json!({"userToken":"target","indexes":[index_a("products")],"cutoffMs":node.cutoff,"all":true}),
    ] {
        assert_eq!(
            call(
                &client,
                &node,
                Some(ADMIN),
                json!({"operation":"apply","customerPrefix":PREFIX_A,"deletion":invalid})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let mut negative = apply(&node);
    negative["deletion"]["cutoffMs"] = json!(-1);
    assert_eq!(
        call(&client, &node, Some(ADMIN), negative).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut profile = apply(&node);
    profile["deletion"]["profileOnly"] = json!(true);
    let (code, body) = call(&client, &node, Some(ADMIN), profile).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(body["code"], "SHARED_PROFILE_UNSUPPORTED");
    assert_eq!(
        snapshot(&client, &node).await,
        before,
        "refused calls changed events or profiles"
    );
    assert_eq!(
        disk(&node.data),
        before_disk,
        "refused calls changed the disk"
    );
}
fn assert_applied(value: &Value) {
    assert_eq!(
        value["events"]["products"],
        json!(["neighbor", "new-buffered", "new-persisted"]),
        "receipt cutoff or primary token scope was lost: {value}"
    );
    assert_eq!(
        value["events"]["other"],
        json!([
            "neighbor",
            "new-buffered",
            "new-persisted",
            "old-buffered",
            "old-persisted"
        ]),
        "another customer's physical index changed"
    );
    assert_eq!(
        value["profiles"],
        json!({"target":true,"neighbor":true}),
        "shared profiles must survive event deletion"
    );
}
#[tokio::test]
async fn real_ha_apply_receipt_cutoff_exact_scope_repeat_and_newer_activity() {
    let node = server("normal").await;
    let client = client();
    let (code, body) = call(&client, &node, Some(ADMIN), apply(&node)).await;
    assert_eq!(code, StatusCode::OK, "HA Apply did not complete: {body}");
    assert_eq!(
        body,
        json!({"protocol":1,"applied":true,"cutoffMs":node.cutoff})
    );
    assert_applied(&snapshot(&client, &node).await);
    let bytes = disk(&node.data);
    assert_eq!(
        call(&client, &node, Some(ADMIN), apply(&node)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        disk(&node.data),
        bytes,
        "identical second pass rewrote unchanged files"
    );
    client
        .post(format!("{}/fixture/new", node.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        call(&client, &node, Some(ADMIN), apply(&node)).await.0,
        StatusCode::OK
    );
    let rows = snapshot(&client, &node).await;
    assert_eq!(
        rows["events"]["products"],
        json!(["after-success", "neighbor", "new-buffered", "new-persisted"]),
        "new receipts must stay and late old receipts must go on the second pass"
    );
}
#[tokio::test]
async fn real_ha_apply_waits_for_inflight_batch_and_preserves_its_later_receipts() {
    let node = server("inflight").await;
    let client = client();
    marker(&node.root.path().join("taken")).await;
    let mut applying = Box::pin(call(&client, &node, Some(ADMIN), apply(&node)));
    let purge_started = node.root.path().join("purge-started");
    tokio::select! {
        _ = marker(&purge_started) => {},
        result = &mut applying => panic!("Apply completed before the held publication: {result:?}"),
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut applying)
            .await
            .is_err(),
        "Apply must remain pending while the taken batch cannot publish"
    );
    std::fs::write(node.root.path().join("release"), b"release").unwrap();
    let (code, body) = applying.await;
    assert_eq!(
        code,
        StatusCode::OK,
        "taken batch must finish and be erased before response: {body}"
    );
    assert_applied(&snapshot(&client, &node).await);
}
#[tokio::test]
async fn real_ha_check_refuses_an_unbound_collector_before_mutating_anything() {
    let node = server("unbound").await;
    let client = client();
    let before = snapshot(&client, &node).await;
    let bytes = disk(&node.data);
    for body in [check(PREFIX_A), apply(&node)] {
        let (code, body) = call(&client, &node, Some(ADMIN), body).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"status":503,"message":"Analytics admission root is unavailable"})
        );
    }
    assert_eq!(snapshot(&client, &node).await, before);
    assert_eq!(disk(&node.data), bytes);
}
fn event(index: &str, token: &str, object: &str, receipt: i64, timestamp: i64) -> InsightEvent {
    let mut event:InsightEvent=serde_json::from_value(json!({"eventType":"view","eventName":"Viewed","index":index,"userToken":token,"objectIDs":[object],"timestamp":timestamp})).unwrap();
    event.received_at_ms = Some(receipt);
    event
}
#[derive(Clone)]
struct Fixture {
    collector: Arc<AnalyticsCollector>,
    data: PathBuf,
    cutoff: i64,
    discovery: bool,
}
async fn fixture_status(State(f): State<Fixture>) -> Json<Value> {
    f.collector.flush_all();
    let query = AnalyticsQueryEngine::new(f.collector.config().clone());
    let mut events = json!({});
    let mut indexes = vec![
        ("products", index_a("products")),
        ("other", index_b("products")),
    ];
    if f.discovery {
        indexes.extend([
            ("retired", index_a("retired")),
            ("buffered", index_a("buffered")),
        ]);
    }
    for (alias, index) in indexes {
        let rows = query
            .query_events(&index, "SELECT object_ids FROM events ORDER BY object_ids")
            .await
            .unwrap();
        events[alias] = json!(rows
            .iter()
            .map(
                |row| serde_json::from_str::<Vec<String>>(row["object_ids"].as_str().unwrap())
                    .unwrap()[0]
                    .clone()
            )
            .collect::<Vec<_>>());
    }
    let profiles = PersonalizationProfileStore::new(&f.data);
    Json(
        json!({"events":events,"profiles":{"target":profiles.load_profile("target").unwrap().is_some(),"neighbor":profiles.load_profile("neighbor").unwrap().is_some()}}),
    )
}
async fn fixture_recover(State(f): State<Fixture>) -> StatusCode {
    f.collector.set_insight_write_hook_for_test(None);
    StatusCode::OK
}
async fn fixture_new(State(f): State<Fixture>) -> StatusCode {
    f.collector.record_insight(event(
        &index_a("products"),
        "target",
        "after-success",
        f.cutoff + 2,
        f.cutoff - 100,
    ));
    f.collector.record_insight(event(
        &index_a("products"),
        "target",
        "late-old-receipt",
        f.cutoff,
        f.cutoff + 100,
    ));
    StatusCode::OK
}
fn hold_batch(collector: &Arc<AnalyticsCollector>, root: &Path) {
    let held = root.to_path_buf();
    let purge = held.clone();
    let once = std::sync::atomic::AtomicBool::new(false);
    collector.set_insight_hook_for_test(
        false,
        Arc::new(move || {
            if once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::fs::write(held.join("taken"), b"taken").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !held.join("release").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "in-flight flush was not released"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }),
    );
    collector.set_insight_hook_for_test(
        true,
        Arc::new(move || {
            std::fs::write(purge.join("purge-started"), b"purge").unwrap();
        }),
    );
    let collector = Arc::clone(collector);
    std::thread::spawn(move || collector.flush_insights());
}
#[test]
fn internal_deletion_process_child() {
    let Some(root) = std::env::var_os("INTERNAL_DELETE_PROCESS") else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(serve_fixture(PathBuf::from(root)));
}

async fn serve_fixture(root: PathBuf) {
    let mode = std::env::var("INTERNAL_DELETE_MODE").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let data = TempDir::new_in(&root).unwrap();
    let state = TestStateBuilder::new(&data).with_analytics().build_shared();
    assert!(
        state.replication_manager.is_none(),
        "HA fixture must not configure replication peers"
    );
    for index in [index_a("products"), index_b("products"), index_a("empty")] {
        state.manager.create_tenant(&index).unwrap();
    }
    if mode == "discovery" {
        state.manager.create_tenant(&index_a("buffered")).unwrap();
    }
    let collector = AnalyticsCollector::new(AnalyticsConfig {
        enabled: true,
        data_dir: data.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    });
    if mode != "unbound" {
        state
            .manager
            .set_analytics_collector(Arc::clone(&collector));
    }
    let cutoff = chrono::Utc::now().timestamp_millis() - 100;
    if mode == "retry" {
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| {
            Err("injected full disk before publication".to_owned())
        })));
    }
    seed(&collector, cutoff);
    if mode == "parked" {
        let quarantine = data
            .path()
            .join("analytics/_fj_index_deletion_quarantine")
            .join(index_a("products"));
        collector
            .stage_index_deletion(&index_a("products"), &quarantine)
            .unwrap();
    }
    if mode == "retry" {
        collector.flush_insights();
    }
    if mode == "discovery" {
        let retired = index_a("retired");
        let mut events = vec![
            event(&retired, "target", "retired-target", cutoff, cutoff),
            event(&retired, "neighbor", "retired-neighbor", cutoff, cutoff),
        ];
        for event in &mut events {
            event.received_at_ms = None;
        }
        flapjack::analytics::writer::flush_insight_events(
            &events,
            &collector.config().events_dir(&retired),
        )
        .unwrap();
        assert!(!data.path().join(&retired).exists());
        collector.record_insight(event(
            &index_a("buffered"),
            "target",
            "buffer-only",
            cutoff,
            cutoff,
        ));
    }
    let profiles = PersonalizationProfileStore::new(data.path());
    for token in ["target", "neighbor"] {
        profiles
            .save_profile(&PersonalizationProfile {
                user_token: token.to_owned(),
                last_event_at: Some(chrono::Utc::now().to_rfc3339()),
                scores: BTreeMap::from([(
                    "brand".to_owned(),
                    BTreeMap::from([("saved".to_owned(), 20)]),
                )]),
            })
            .unwrap();
    }
    state
        .manager
        .enable_ha_log(
            flapjack::index::ha_log::HaLogConfig::from_env()
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(state.manager.ha_log().is_some());
    let keys = Arc::new(KeyStore::load_or_create(data.path(), ADMIN));
    let key = keys
        .create_key(ApiKey {
            hash: String::new(),
            salt: String::new(),
            hmac_key: None,
            created_at: 0,
            acl: vec!["deleteObject".to_owned()],
            description: String::new(),
            indexes: vec![index_a("products")],
            max_hits_per_query: 0,
            max_queries_per_ip_per_hour: 0,
            query_parameters: String::new(),
            referers: vec![],
            restrict_sources: None,
            validity: 0,
        })
        .1;
    let app = crate::router::build_router(
        state,
        Some(keys),
        Arc::clone(&collector),
        Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
        data.path(),
        crate::router::RouterConfig {
            cors_mode: crate::startup::CorsMode::LoopbackOnly,
            disable_dashboard: true,
            replication_api_key: None,
            api_profile: crate::api_profile::ApiProfile::Full,
        },
    );
    if mode == "inflight" {
        hold_batch(&collector, &root);
    }
    let app = Router::new()
        .route("/fixture/status", get(fixture_status))
        .route("/fixture/new", post(fixture_new))
        .route("/fixture/recover", post(fixture_recover))
        .with_state(Fixture {
            collector,
            data: data.path().to_path_buf(),
            cutoff,
            discovery: mode == "discovery",
        })
        .merge(app);
    let ready = serde_json::to_vec(&json!({
        "url": format!("http://{address}"),
        "data": data.path(),
        "key": key,
        "cutoff": cutoff,
    }))
    .unwrap();
    flapjack::index::atomic_write_file(&root.join("ready"), &ready).unwrap();
    axum::serve(listener, app).await.unwrap();
}
fn seed(collector: &Arc<AnalyticsCollector>, cutoff: i64) {
    for index in [index_a("products"), index_b("products")] {
        collector.record_insight(event(
            &index,
            "target",
            "old-persisted",
            cutoff,
            cutoff + 1000,
        ));
        collector.record_insight(event(
            &index,
            "target",
            "new-persisted",
            cutoff + 1,
            cutoff - 1000,
        ));
        collector.record_insight(event(&index, "neighbor", "neighbor", cutoff, cutoff));
    }
    collector.flush_all();
    for index in [index_a("products"), index_b("products")] {
        collector.record_insight(event(
            &index,
            "target",
            "old-buffered",
            cutoff,
            cutoff + 1000,
        ));
        collector.record_insight(event(
            &index,
            "target",
            "new-buffered",
            cutoff + 1,
            cutoff - 1000,
        ));
    }
}

#[tokio::test]
async fn real_ha_check_discovers_exact_customer_disk_buffer_and_retired_indexes() {
    let node = server("discovery").await;
    let client = client();
    let retired = index_a("retired");
    let buffered_events = node
        .data
        .join("analytics")
        .join(index_a("buffered"))
        .join("events");
    assert!(
        !node.data.join(&retired).exists(),
        "retired tenant must not exist"
    );
    assert!(
        !buffered_events.exists(),
        "buffer-only fixture was already flushed"
    );
    let before = chrono::Utc::now().timestamp_millis();
    let (code, body) = call(&client, &node, Some(ADMIN), check(PREFIX_A)).await;
    let after = chrono::Utc::now().timestamp_millis();
    assert_eq!(code, StatusCode::OK, "Check failed: {body}");
    assert_eq!(body["indexes"], json!([index_a("buffered"), index_a("products"), retired]), "Check must discover deleted data and buffer-only data without crossing the last customer-prefix digit");
    let clock = body["serverTimeMs"].as_i64().unwrap();
    assert!(
        clock >= before && clock <= after,
        "Check must return the server receipt clock"
    );
    assert!(
        !buffered_events.exists(),
        "Check must discover memory without flushing it"
    );
    let (code, other) = call(&client, &node, Some(ADMIN), check(PREFIX_B)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(other["indexes"], json!([index_b("products")]));
    let saved = snapshot(&client, &node).await;
    let bytes = disk(&node.data);
    let mut mixed = apply(&node);
    mixed["deletion"]["indexes"] = json!([index_a("products"), index_b("products")]);
    let (code, body) = call(&client, &node, Some(ADMIN), mixed).await;
    assert_eq!(
        code,
        StatusCode::BAD_REQUEST,
        "mixed-prefix Apply must be refused in full"
    );
    assert_eq!(
        body,
        json!({"status":400,"message":"Every index must start with customerPrefix"})
    );
    assert_eq!(
        snapshot(&client, &node).await,
        saved,
        "mixed scope removed a customer's events"
    );
    assert_eq!(
        disk(&node.data),
        bytes,
        "mixed scope changed files before refusal"
    );
    let mut deletion = apply(&node);
    deletion["deletion"]["indexes"] = json!([index_a("retired")]);
    assert_eq!(
        call(&client, &node, Some(ADMIN), deletion).await.0,
        StatusCode::OK
    );
    let remaining = snapshot(&client, &node).await;
    assert_eq!(
        remaining["events"]["retired"],
        json!(["retired-neighbor"]),
        "Apply must delete old event data even without a live tenant"
    );
    assert_eq!(remaining["events"]["other"], saved["events"]["other"]);
    assert_eq!(remaining["events"]["products"], saved["events"]["products"]);
}

#[tokio::test]
async fn real_ha_customer_prefix_rejects_missing_malformed_and_non_string_values() {
    let node = server("normal").await;
    let client = client();
    let before = snapshot(&client, &node).await;
    let bytes = disk(&node.data);
    let invalid = [
        Value::Null,
        json!(""),
        json!(&PREFIX_A[..32]),
        json!(PREFIX_A.to_uppercase()),
        json!(format!("g{}", &PREFIX_A[1..])),
        json!(format!("{PREFIX_A}_")),
        json!(17),
        json!([]),
        json!(format!("é{}", &PREFIX_A[2..])),
    ];
    for prefix in invalid {
        for mut body in [check(PREFIX_A), apply(&node)] {
            body["customerPrefix"] = prefix.clone();
            let (code, body) = call(&client, &node, Some(ADMIN), body).await;
            assert_eq!(
                code,
                StatusCode::BAD_REQUEST,
                "malformed customer prefix reached the operation"
            );
            assert_eq!(
                body,
                json!({"status":400,"message":"customerPrefix must be 32 lowercase hexadecimal characters followed by _"})
            );
        }
    }
    for mut body in [check(PREFIX_A), apply(&node)] {
        body.as_object_mut().unwrap().remove("customerPrefix");
        assert_eq!(
            call(&client, &node, Some(ADMIN), body).await.0,
            StatusCode::BAD_REQUEST,
            "customerPrefix is required"
        );
    }
    assert_eq!(snapshot(&client, &node).await, before);
    assert_eq!(disk(&node.data), bytes);
}

#[tokio::test]
async fn real_ha_check_and_apply_include_failed_batches_before_successful_retry() {
    let node = server("retry").await;
    let client = client();
    let before = disk(&node.data.join("analytics"));
    assert!(
        before
            .keys()
            .all(|path| path.extension().is_none_or(|ext| ext != "parquet")),
        "fixture must hold failed events, not published files"
    );
    for (prefix, index) in [
        (PREFIX_A, index_a("products")),
        (PREFIX_B, index_b("products")),
    ] {
        let (code, body) = call(&client, &node, Some(ADMIN), check(prefix)).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            body["indexes"],
            json!([index]),
            "Check omitted an index held in retry batches"
        );
    }
    let (code, body) = call(&client, &node, Some(ADMIN), apply(&node)).await;
    assert_eq!(
        code,
        StatusCode::OK,
        "Apply failed while events were retained: {body}"
    );
    client
        .post(format!("{}/fixture/recover", node.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_applied(&snapshot(&client, &node).await);
}

#[tokio::test]
async fn real_ha_parked_events_are_discovered_and_apply_refuses_without_effects() {
    let node = server("parked").await;
    let client = client();
    let before = disk(&node.data);
    let (status, body) = call(&client, &node, Some(ADMIN), check(PREFIX_A)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["indexes"], json!([index_a("products")]));
    let (status, body) = call(&client, &node, Some(ADMIN), apply(&node)).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "parked events must not be acknowledged as erased"
    );
    assert_eq!(
        body,
        json!({"message":"Parked event data is awaiting index deletion cleanup. Repeat the request.","status":503})
    );
    assert_eq!(
        disk(&node.data),
        before,
        "refused Apply changed lifecycle-owned files"
    );
}
