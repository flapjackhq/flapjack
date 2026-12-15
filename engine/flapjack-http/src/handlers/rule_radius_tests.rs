//! Radius admission belongs at save; historical rules remain searchable.
use crate::auth::AuthenticatedAppId;
use crate::handlers::rules;
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{post, put},
    Extension, Router,
};
use flapjack::{index::rules::RuleStore, Document};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn router(state: Arc<super::AppState>) -> Router {
    Router::new()
        .route(
            "/1/indexes/:indexName/rules/:objectID",
            put(rules::save_rule),
        )
        .route("/1/indexes/:indexName/rules/batch", post(rules::save_rules))
        .route(
            "/1/indexes/:indexName/query",
            post(crate::handlers::search::search),
        )
        .layer(Extension(AuthenticatedAppId("rule-radius-test".into())))
        .with_state(state)
}
fn rule(id: &str, radius: Value) -> Value {
    json!({"objectID":id,"consequence":{"params":{"aroundRadius":radius}}})
}
async fn send(router: &Router, method: &str, path: &str, value: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status(), body_json(response).await)
}
async fn fixture() -> (TempDir, Arc<super::AppState>, Router) {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("docs").unwrap();
    state
        .manager
        .add_documents_durable(
            "docs",
            vec![
                Document::from_json(&json!({"objectID":"origin","_geoloc":{"lat":0,"lng":0}}))
                    .unwrap(),
                Document::from_json(&json!({"objectID":"near","_geoloc":{"lat":0.001,"lng":0}}))
                    .unwrap(),
                Document::from_json(&json!({"objectID":"far","_geoloc":{"lat":10,"lng":0}}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let app = router(state.clone());
    (root, state, app)
}

#[tokio::test]
async fn rule_radius_invalid_single_save_is_named_and_preserves_previous_rule() {
    let (root, state, app) = fixture().await;
    assert_eq!(
        send(
            &app,
            "PUT",
            "/1/indexes/docs/rules/radius",
            rule("radius", json!(1000))
        )
        .await
        .0,
        StatusCode::OK
    );
    for invalid in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!(1000.0),
        json!("1000"),
        json!(""),
        json!("bad"),
        json!(true),
        json!([]),
        json!({}),
    ] {
        let (status, body) = send(
            &app,
            "PUT",
            "/1/indexes/docs/rules/radius",
            rule("radius", invalid),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["message"].as_str().unwrap().contains("aroundRadius"));
        assert!(body["message"].as_str().unwrap().contains("radius"));
        let stored = RuleStore::load(&root.path().join("docs/rules.json")).unwrap();
        assert_eq!(
            stored
                .get("radius")
                .unwrap()
                .consequence
                .params
                .as_ref()
                .unwrap()
                .around_radius,
            Some(json!(1000))
        );
    }
    let (status, _) = send(
        &app,
        "PUT",
        "/1/indexes/new-target/rules/bad",
        rule("bad", json!(0)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!root.path().join("new-target").exists());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn rule_radius_batch_preflight_preserves_clear_and_prefix() {
    let (root, state, app) = fixture().await;
    assert_eq!(
        send(
            &app,
            "PUT",
            "/1/indexes/docs/rules/seed",
            rule("seed", json!(1000))
        )
        .await
        .0,
        StatusCode::OK
    );
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/docs/rules/batch?clearExistingRules=true",
        json!([rule("prefix", json!(1)), rule("bad", json!(-1))]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains("aroundRadius"));
    let stored = RuleStore::load(&root.path().join("docs/rules.json")).unwrap();
    assert!(stored.get("seed").is_some());
    assert!(stored.get("prefix").is_none() && stored.get("bad").is_none());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn rule_radius_valid_defaults_and_overrides_keep_their_hits() {
    let (_root, state, app) = fixture().await;
    for (radius, count) in [
        (json!(1), 1),
        (json!(1000), 2),
        (json!("all"), 3),
        (Value::Null, 2),
    ] {
        let (status, body) = send(
            &app,
            "PUT",
            "/1/indexes/docs/rules/radius",
            rule("radius", radius),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            &app,
            "POST",
            "/1/indexes/docs/query",
            json!({"aroundLatLng":"0,0","aroundRadius":1000}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["nbHits"], count, "{body}");
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn rule_radius_legacy_bad_override_keeps_request_or_automatic_radius_without_error() {
    let (root, state, app) = fixture().await;
    for invalid in [json!(0), json!(-1), json!("bad"), json!("1000"), json!(1.5)] {
        // Direct store construction models an already-saved historical rule.
        let mut store = RuleStore::new();
        store.insert(serde_json::from_value(rule("legacy", invalid)).unwrap());
        store.save(&root.path().join("docs/rules.json")).unwrap();
        state.manager.invalidate_rules_cache("docs");
        for (query, count) in [
            (json!({"aroundLatLng":"0,0","aroundRadius":1000}), 2),
            (json!({"aroundLatLng":"0,0"}), 3),
        ] {
            let (status, body) = send(&app, "POST", "/1/indexes/docs/query", query.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body["nbHits"], count,
                "legacy bad radius must not override validated request/automatic radius: {body}"
            );
            if query.get("aroundRadius").is_none() {
                assert!(
                    body["automaticRadius"]
                        .as_str()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap()
                        > 0
                );
            }
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn rule_radius_refusal_precedes_ha_admission_for_both_save_routes() {
    use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
    let _env = ENV_MUTEX.lock().unwrap();
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
    let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete");
    let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
    let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _token = EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test");
    let _identities =
        EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"rule-radius"}"#);
    let _pipeline = EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "0");
    let (root, state, app) = fixture().await;
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let before = state
        .manager
        .get_oplog("docs")
        .unwrap()
        .committed_seq()
        .unwrap();
    for (method, path, body) in [
        ("PUT", "/1/indexes/docs/rules/bad", rule("bad", json!(0))),
        (
            "POST",
            "/1/indexes/docs/rules/batch",
            json!([rule("bad", json!(0))]),
        ),
    ] {
        let (status, body) = send(&app, method, path, body).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a follower must reject the bad rule before native admission: {body}"
        );
        assert!(body["message"].as_str().unwrap().contains("aroundRadius"));
    }
    assert!(!root.path().join("docs/rules.json").exists());
    assert_eq!(
        state
            .manager
            .get_oplog("docs")
            .unwrap()
            .committed_seq()
            .unwrap(),
        before
    );
    state.manager.graceful_shutdown().await;
}
