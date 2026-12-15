//! New writes validate geo before admission; historical core loads remain separate.
use super::*;
use crate::auth::AuthenticatedAppId;
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{
    body::Body,
    http::Request,
    routing::{post, put},
    Extension, Router,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:indexName", post(add_record_auto_id))
        .route("/1/indexes/:indexName/batch", post(add_documents))
        .route("/1/indexes/:indexName/:objectID", put(put_object))
        .route(
            "/1/indexes/:indexName/:objectID/partial",
            post(partial_update_object),
        )
        .layer(Extension(AuthenticatedAppId("geo-admission-test".into())))
        .with_state(state)
}

async fn send(app: Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn seed(state: &Arc<AppState>, tenant: &str) {
    state.manager.create_tenant(tenant).unwrap();
    state
        .manager
        .add_documents_durable(
            tenant,
            vec![Document::from_json(&json!({
                "objectID":"invalid","title":"original","_geoloc":{"lat":0,"lng":0}
            }))
            .unwrap()],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn geo_admission_new_add_replace_and_partial_refuse_bad_coordinates() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    seed(&state, "geoin").await;
    for (method, path) in [
        ("POST", "/1/indexes/geoin"),
        ("PUT", "/1/indexes/geoin/invalid"),
        ("POST", "/1/indexes/geoin/invalid/partial"),
    ] {
        for (geo, field) in [
            (json!({"lat":"45","lng":90}), "_geoloc.lat"),
            (json!({"lat":"north","lng":0}), "_geoloc.lat"),
            (json!({"lat":0,"lng":""}), "_geoloc.lng"),
            (json!({"lat":91,"lng":0}), "_geoloc.lat"),
            (json!({"lat":0,"lng":-181}), "_geoloc.lng"),
            (
                json!([{"lat":0,"lng":0},{"lat":0,"lng":"90"}]),
                "_geoloc[1].lng",
            ),
        ] {
            let (status, body) = send(
                app(state.clone()),
                method,
                path,
                json!({"objectID":"invalid","_geoloc":geo}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}: {body}");
            let message = body["message"].as_str().unwrap();
            assert!(
                message.contains("invalid") && message.contains(field),
                "{body}"
            );
            let original = state
                .manager
                .get_document("geoin", "invalid")
                .unwrap()
                .unwrap();
            assert_eq!(
                original.fields.get("title"),
                Some(&FieldValue::Text("original".into()))
            );
        }
    }
    // Atomic partial Add must validate the new location inside its operation.
    let (status, body) = send(
        app(state.clone()),
        "POST",
        "/1/indexes/geoin/invalid/partial",
        json!({"_geoloc":{"_operation":"Add","value":{"lat":"45","lng":90}}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_admission_refuses_entire_batch_before_clear_or_another_index_writes() {
    for multi in [false, true] {
        for action in ["addObject", "partialUpdateObject"] {
            let root = TempDir::new().unwrap();
            let state = TestStateBuilder::new(&root).build_shared();
            seed(&state, "geoin").await;
            seed(&state, "second").await;
            let good =
                json!({"action":"addObject","body":{"objectID":"prefix","title":"must not land"}});
            let bad = json!({"action":action,"body":{"objectID":"invalid","_geoloc":{"lat":"45","lng":90}}});
            let requests = if multi {
                let mut good = good;
                let mut bad = bad;
                good["indexName"] = json!("geoin");
                bad["indexName"] = json!("second");
                json!([good, bad])
            } else {
                json!([good,{"action":"clear"},bad])
            };
            let path = if multi {
                "/1/indexes/*/batch"
            } else {
                "/1/indexes/geoin/batch"
            };
            let (status, body) = send(
                app(state.clone()),
                "POST",
                path,
                json!({"requests":requests}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body["message"].as_str().unwrap().contains("_geoloc.lat"));
            for tenant in ["geoin", "second"] {
                assert!(state
                    .manager
                    .get_document(tenant, "prefix")
                    .unwrap()
                    .is_none());
                assert!(
                    state
                        .manager
                        .get_document(tenant, "invalid")
                        .unwrap()
                        .is_some(),
                    "clear must not run"
                );
            }
            state.manager.graceful_shutdown().await;
        }
    }
}

#[tokio::test]
async fn geo_admission_valid_numeric_points_keep_their_json_and_bounds() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    let geo = json!([{"lat":90,"lng":180},{"lat":-90.0,"lng":-180.0},{"lat":45,"lng":90}]);
    let (status, body) = send(
        app(state.clone()),
        "POST",
        "/1/indexes/geoin",
        json!({"objectID":"valid","_geoloc":geo}),
    )
    .await;
    assert!(status.is_success(), "{body}");
    assert_eq!(
        state
            .manager
            .get_document("geoin", "valid")
            .unwrap()
            .unwrap()
            .to_json()["_geoloc"],
        geo
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_admission_refuses_nonfinite_native_fields_before_customer_write() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("geoin").unwrap();
    for number in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let document = Document {
            id: "nonfinite".into(),
            fields: HashMap::from([(
                "_geoloc".into(),
                FieldValue::Object(HashMap::from([
                    ("lat".into(), FieldValue::Float(number)),
                    ("lng".into(), FieldValue::Integer(0)),
                ])),
            )]),
        };
        let result =
            validate_geoloc_admission(|| document.id.clone(), document.fields.get("_geoloc"));
        assert!(
            matches!(result,Err(FlapjackError::InvalidQuery(ref message))
            if message.contains("nonfinite") && message.contains("_geoloc.lat")),
            "{result:?}"
        );
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_admission_refusal_does_not_create_a_missing_target() {
    for (method, path) in [
        ("POST", "/1/indexes/new_target"),
        ("PUT", "/1/indexes/new_target/invalid"),
        ("POST", "/1/indexes/new_target/invalid/partial"),
    ] {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).build_shared();
        let (status, body) = send(
            app(state.clone()),
            method,
            path,
            json!({"objectID":"invalid","_geoloc":{"lat":"45","lng":90}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            !root.path().join("new_target").exists(),
            "refusal must precede target creation"
        );
        state.manager.graceful_shutdown().await;
    }
}
