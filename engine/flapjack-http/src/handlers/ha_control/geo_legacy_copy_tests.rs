//! Existing records are copied, not re-admitted as new customer writes.
use super::*;
use crate::auth::AuthenticatedAppId;
use crate::test_helpers::{body_json, EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX};
use axum::{
    body::Body,
    http::Request,
    routing::{get, post},
    Extension, Router,
};
use std::time::Duration;
use tower::ServiceExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn geo_admission_legacy_replacement_copies_and_serves_stored_records() {
    let _env = ENV_MUTEX.lock().unwrap();
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let root = tempfile::tempdir().unwrap();
    let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
    let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete");
    let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
    let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _token = EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test");
    let _identities = EnvVarRestoreGuard::set(
        "FLAPJACK_HA_INDEX_IDENTITIES",
        r#"{"docs":"legacy-destination","source":"legacy-source"}"#,
    );
    let _prefix = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "legacy-replacement-proof");
    let _pipeline = EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "0");
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("docs").unwrap();
    state.manager.create_tenant("source").unwrap();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let log = state.manager.ha_log().unwrap();
    for name in ["source", "docs"] {
        assert!(log.promote(&state.manager, name, 1).await.unwrap());
    }
    let records = vec![
        json!({"objectID":"strings","title":"legacy","_geoloc":{"lat":"45","lng":"90"}}),
        json!({"objectID":"out-of-range","title":"legacy","_geoloc":{"lat":91,"lng":181}}),
        json!({"objectID":"mixed","title":"legacy","_geoloc":[{"lat":"0","lng":0},{"lat":0,"lng":0}]}),
    ];
    // Raw core insertion constructs records admitted by an older HTTP engine.
    state
        .manager
        .add_documents_durable(
            "source",
            records
                .iter()
                .map(|record| flapjack::Document::from_json(record).unwrap())
                .collect(),
        )
        .await
        .unwrap();
    state
        .manager
        .add_documents_durable(
            "docs",
            vec![flapjack::Document::from_json(&json!({"objectID":"old-destination"})).unwrap()],
        )
        .await
        .unwrap();
    let id = "legacy-replacement".to_owned();
    let Json(started) = start(
        State(state.clone()),
        Json(StartRequest {
            id: id.clone(),
            source: "source".into(),
            destination: "docs".into(),
        }),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "replacement must start: {}",
            axum::response::IntoResponse::into_response(error).status()
        )
    });
    assert_eq!(started["id"], id);
    let record = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = state.manager.ha_replace_jobs().get(&id).unwrap().0;
            if record.phase.is_terminal() {
                break record;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("replacement must finish within its test bound");
    assert_eq!(
        record.phase,
        Phase::Committed,
        "legacy records must copy: {record:?}"
    );
    let router = Router::new()
        .route("/1/indexes/:indexName/:objectID", get(objects::get_object))
        .route(
            "/1/indexes/:indexName/query",
            post(crate::handlers::search::search),
        )
        .layer(Extension(AuthenticatedAppId("legacy-copy".into())))
        .with_state(state.clone());
    for expected in &records {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/1/indexes/docs/{}",
                        expected["objectID"].as_str().unwrap()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["_geoloc"], expected["_geoloc"]);
    }
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/1/indexes/docs/old-destination")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    for (query, expected) in [
        (json!({"query":"legacy"}), 3),
        (
            json!({"query":"legacy","aroundLatLng":"0,0","aroundRadius":1}),
            1,
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/1/indexes/docs/query")
                    .header("content-type", "application/json")
                    .body(Body::from(query.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["nbHits"], expected, "{body}");
        if expected == 1 {
            assert_eq!(body["hits"][0]["objectID"], "mixed");
        }
    }
    state.manager.graceful_shutdown().await;
}
