use super::*;
use crate::auth::{ApiKey, KeyStore};
use crate::test_helpers::{body_json, send_empty_request, send_json_request, TestStateBuilder};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
    routing::{delete, get, post},
    Router,
};
use flapjack::analytics::schema::SearchEvent;
use flapjack::analytics::{AnalyticsConfig, AnalyticsQueryEngine};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

include!("insights_durability_tests.rs");

#[path = "insights_contract_tests.rs"]
mod contract;

#[path = "insights_unknown_index_tests.rs"]
mod unknown_index;

fn test_analytics_config(tmp: &TempDir) -> AnalyticsConfig {
    AnalyticsConfig {
        enabled: true,
        data_dir: tmp.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 10_000,
        retention_days: 90,
    }
}

fn app_router(collector: Arc<AnalyticsCollector>) -> Router {
    let profile_store_base_path = collector
        .config()
        .data_dir
        .parent()
        .expect("test analytics dir should have a parent")
        .to_path_buf();
    app_router_with_base(collector, profile_store_base_path)
}

/// Build the test router with a custom profile store base path for GDPR delete integration tests.
fn app_router_with_base(
    collector: Arc<AnalyticsCollector>,
    profile_store_base_path: std::path::PathBuf,
) -> Router {
    app_router_with_base_and_notifier(collector, profile_store_base_path, None)
}

fn app_router_with_base_and_notifier(
    collector: Arc<AnalyticsCollector>,
    profile_store_base_path: std::path::PathBuf,
    gdpr_notifier: Option<Arc<crate::notifications::NotificationService>>,
) -> Router {
    let gdpr_state = GdprDeleteState {
        analytics_collector: Arc::clone(&collector),
        profile_store_base_path,
        gdpr_notifier,
    };
    Router::new()
        .route("/1/events", post(post_events))
        .route("/1/events/debug", get(get_debug_events))
        .with_state(collector)
        .merge(
            Router::new()
                .route(
                    "/1/indexes/:indexName/usertokens/:userToken",
                    delete(delete_index_usertoken),
                )
                .route("/1/usertokens/:userToken", delete(delete_usertoken))
                .with_state(gdpr_state),
        )
}

/// Assert the standard malformed-event HTTP statuses used by the JSON and handler layers.
fn assert_rejected_event_status(status: StatusCode) {
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
        "expected 400 or 422, got {status}"
    );
}

fn pbv3_search_event(index: &str, query_id: &str, user_token: &str) -> SearchEvent {
    SearchEvent {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        query: "shoes".to_string(),
        query_id: Some(query_id.to_string()),
        index_name: index.to_string(),
        nb_hits: 1,
        processing_time_ms: 1,
        user_token: Some(user_token.to_string()),
        user_ip: None,
        filters: None,
        facets: None,
        analytics_tags: None,
        page: 0,
        hits_per_page: 20,
        has_results: true,
        country: None,
        region: None,
        experiment_id: None,
        variant_id: None,
        assignment_method: None,
    }
}

fn pbv3_key(key_store: &KeyStore, indexes: Vec<String>, max_per_hour: i64) -> String {
    key_store
        .create_key(ApiKey {
            hash: String::new(),
            salt: String::new(),
            hmac_key: None,
            created_at: 0,
            acl: vec!["search".to_string()],
            description: "PBV3 Insights test key".to_string(),
            indexes,
            max_hits_per_query: 0,
            max_queries_per_ip_per_hour: max_per_hour,
            query_parameters: String::new(),
            referers: vec![],
            restrict_sources: None,
            validity: 0,
        })
        .1
}

fn pbv3_production_app(
    tmp: &TempDir,
    collector: Arc<AnalyticsCollector>,
    key_store: Arc<KeyStore>,
) -> Router {
    crate::router::build_router(
        TestStateBuilder::new(tmp).with_analytics().build_shared(),
        Some(key_store),
        collector,
        Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
        tmp.path(),
        crate::router::RouterConfig {
            cors_mode: crate::startup::CorsMode::LoopbackOnly,
            disable_dashboard: true,
            replication_api_key: None,
            api_profile: crate::api_profile::ApiProfile::Full,
        },
    )
}

async fn pbv3_authed_event_request(
    app: &Router,
    api_key: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/1/events")
                .header("content-type", "application/json")
                .header("x-algolia-application-id", "pbv3-app")
                .header("x-algolia-api-key", api_key)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn customer_token_events_preserve_correlation_rates_and_deletion() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let index = "tenant__products";
    let user_token = "anonymous-018f6b5e-4d3c-7a21-8b9c-0123456789ab";
    let click_query_id = "0123456789abcdef0123456789abcdef";
    let purchase_query_id = "abcdef0123456789abcdef0123456789";

    collector.record_search(pbv3_search_event(index, click_query_id, user_token));
    collector.record_search(pbv3_search_event(index, purchase_query_id, user_token));

    let click = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({
            "events": [{
                "eventType": "click",
                "eventName": "PBV3 Click",
                "index": index,
                "queryID": click_query_id,
                "objectIDs": ["sku-1"],
                "positions": [7],
                "userToken": user_token
            }]
        }),
    )
    .await;
    assert_eq!(click.status(), StatusCode::OK);

    let purchase = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({
            "events": [{
                "eventType": "conversion",
                "eventSubtype": "purchase",
                "eventName": "PBV3 Purchase",
                "index": index,
                "objectIDs": ["sku-1"],
                "objectData": [{
                    "queryID": purchase_query_id,
                    "price": 19.95,
                    "quantity": 2
                }],
                "value": 39.90,
                "currency": "USD",
                "userToken": user_token
            }]
        }),
    )
    .await;
    assert_eq!(purchase.status(), StatusCode::OK);

    collector.flush_all();
    let query = AnalyticsQueryEngine::new(config);
    let rows = query
        .query_events(
            index,
            "SELECT event_type, event_subtype, query_id, user_token, positions, value, currency FROM events ORDER BY event_type",
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "both selected official methods must persist");
    assert_eq!(rows[0]["event_type"], "click");
    assert_eq!(rows[0]["query_id"], click_query_id);
    assert_eq!(rows[0]["positions"], "[7]");
    assert_eq!(rows[0]["user_token"], user_token);
    assert_eq!(rows[1]["event_type"], "conversion");
    assert_eq!(rows[1]["event_subtype"], "purchase");
    assert_eq!(rows[1]["query_id"], purchase_query_id);
    assert_eq!(rows[1]["value"], 39.90);
    assert_eq!(rows[1]["currency"], "USD");
    assert_eq!(rows[1]["user_token"], user_token);

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let ctr = query
        .click_through_rate(index, &today, &today)
        .await
        .unwrap();
    assert_eq!(ctr["trackedSearchCount"], 2);
    assert_eq!(ctr["clickCount"], 1);
    assert_eq!(ctr["rate"], 0.5);
    let purchase_rate = query
        .conversion_rate_for_subtype(index, &today, &today, "purchase")
        .await
        .unwrap();
    assert_eq!(purchase_rate["trackedSearchCount"], 2);
    assert_eq!(purchase_rate["purchaseCount"], 1);
    assert_eq!(purchase_rate["rate"], 0.5);

    let manager = flapjack::IndexManager::new(tmp.path());
    manager.create_tenant(index).unwrap();
    manager
        .add_documents_sync(
            index,
            vec![flapjack::Document {
                id: "sku-1".to_string(),
                fields: [(
                    "brand".to_string(),
                    flapjack::FieldValue::Facet("Example".to_string()),
                )]
                .into_iter()
                .collect(),
            }],
        )
        .await
        .unwrap();
    let strategy = serde_json::from_value(json!({
        "eventsScoring": [{"eventName": "PBV3 Click", "eventType": "click", "score": 10}],
        "facetsScoring": [{"facetName": "brand", "score": 10}],
        "personalizationImpact": 80
    }))
    .unwrap();
    let profile = flapjack::personalization::profile::compute_profile_from_storage(
        &manager,
        &query,
        &strategy,
        user_token,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap()
    .to_profile(user_token);
    assert_eq!(profile.scores["brand"]["Example"], 20);
    let profiles = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
    profiles.save_profile(&profile).unwrap();
    assert_eq!(profiles.load_profile(user_token).unwrap(), Some(profile));

    let position = query
        .average_click_position(index, &today, &today)
        .await
        .unwrap();
    assert_eq!(position["average"], 7.0);
    assert_eq!(position["clickCount"], 1);
    let debug = body_json(send_empty_request(&app, Method::GET, "/1/events/debug").await).await;
    assert_eq!(debug["count"], 2);
    assert!(debug["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|event| event["userToken"] == user_token));

    let other = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({"events": [{
            "eventType": "view", "eventName": "Viewed", "index": index,
            "userToken": "another-customer", "objectIDs": ["sku-2"]
        }]}),
    )
    .await;
    assert_eq!(other.status(), StatusCode::OK);
    collector.flush_all();
    let deleted =
        send_empty_request(&app, Method::DELETE, &format!("/1/usertokens/{user_token}")).await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(profiles.load_profile(user_token).unwrap().is_none());
    let rows = query
        .query_events(index, "SELECT user_token FROM events")
        .await
        .unwrap();
    assert_eq!(rows, vec![json!({"user_token": "another-customer"})]);
    let debug = body_json(send_empty_request(&app, Method::GET, "/1/events/debug").await).await;
    assert_eq!(debug["count"], 1);
    assert_eq!(debug["events"][0]["userToken"], "another-customer");
}

#[tokio::test]
async fn official_linked_event_bodies_accept_and_store_customer_tokens() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let query_id = "43b15df305339e827f0ac0bdc5ebcaa7";
    let shapes = [
        ("click", None, json!({"positions": [7]})),
        ("conversion", None, json!({})),
        ("conversion", Some("addToCart"), json!({})),
        (
            "conversion",
            Some("purchase"),
            json!({
                "objectData": [{"queryID": query_id, "price": 19.95, "quantity": 2}],
                "value": 39.90, "currency": "USD"
            }),
        ),
    ];
    let tokens = [
        "user-123456".to_string(),
        "anonymous-018f6b5e-4d3c-7a21-8b9c-0123456789ab".to_string(),
        "x".repeat(129),
    ];
    let query = AnalyticsQueryEngine::new(config);
    for (token_number, token) in tokens.iter().enumerate() {
        for (shape_number, (kind, subtype, extra)) in shapes.iter().enumerate() {
            let name = format!("Official {token_number} {shape_number}");
            let mut event = json!({
                "eventType": kind, "eventName": name, "index": "products",
                "userToken": token, "authenticatedUserToken": "customer-123",
                "queryID": query_id, "objectIDs": ["sku-1"]
            });
            if let Some(subtype) = subtype {
                event["eventSubtype"] = json!(subtype);
            }
            event
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let response =
                send_json_request(&app, Method::POST, "/1/events", json!({"events": [event]}))
                    .await;
            let status = response.status();
            assert_eq!(
                status,
                StatusCode::OK,
                "{name} rejected: {:?}",
                body_json(response).await
            );
        }
    }
    collector.flush_all();
    let rows = query.query_events("products", "SELECT event_name, event_type, event_subtype, user_token, authenticated_user_token, query_id, object_ids, positions, value, currency FROM events ORDER BY event_name").await.unwrap();
    assert_eq!(rows.len(), tokens.len() * shapes.len());
    for (row, (token, (kind, subtype, _))) in rows.iter().zip(
        tokens
            .iter()
            .flat_map(|token| shapes.iter().map(move |shape| (token, shape))),
    ) {
        assert_eq!(row["user_token"], *token);
        assert_eq!(row["authenticated_user_token"], "customer-123");
        assert_eq!(row["event_type"], *kind);
        assert_eq!(row["event_subtype"], json!(subtype));
        assert_eq!(row["query_id"], query_id);
        assert_eq!(row["object_ids"], "[\"sku-1\"]");
        assert_eq!(
            row["positions"],
            if *kind == "click" {
                json!("[7]")
            } else {
                json!(null)
            }
        );
        if *subtype == Some("purchase") {
            assert_eq!(row["value"], 39.90);
            assert_eq!(row["currency"], "USD");
        }
    }
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        rows.len() as u64
    );
}

#[tokio::test]
async fn invalid_linked_event_bodies_reject_whole_batch_with_existing_error_form() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let valid = json!({
        "eventType": "click", "eventName": "Clicked", "index": "products",
        "userToken": "user-123456", "queryID": "43b15df305339e827f0ac0bdc5ebcaa7",
        "objectIDs": ["sku-1"], "positions": [1]
    });
    for (field, value, error) in [
        (
            "positions",
            json!(null),
            "positions required for click events",
        ),
        (
            "positions",
            json!([]),
            "positions length must match objectIDs length",
        ),
        (
            "positions",
            json!([0]),
            "positions must be one-based positive integers",
        ),
        (
            "queryID",
            json!("bad"),
            "queryID must be 32-char hex string",
        ),
        ("userToken", json!(""), "userToken must be 1-129 characters"),
        (
            "userToken",
            json!("x".repeat(130)),
            "userToken must be 1-129 characters",
        ),
        (
            "userToken",
            json!("../other"),
            "userToken must contain only [a-zA-Z0-9_=/+-]",
        ),
        ("objectIDs", json!([]), "objectIDs must have 1-20 items"),
        (
            "objectIDs",
            json!(vec!["sku"; 21]),
            "objectIDs must have 1-20 items",
        ),
        (
            "eventType",
            json!("_flapjack_recommendation_request"),
            "Invalid eventType: _flapjack_recommendation_request",
        ),
    ] {
        let mut invalid = valid.clone();
        if field == "positions" && value.is_null() {
            invalid.as_object_mut().unwrap().remove(field);
        } else {
            invalid[field] = value;
        }
        let response = send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events": [valid.clone(), invalid]}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(
            body_json(response).await,
            json!({"message": format!("Event batch rejected: event 1: {error}"), "status": 400})
        );
    }
    assert!(collector
        .get_debug_events(100, None, None, None, None, None)
        .is_empty());
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT event_name FROM events")
        .await
        .unwrap();
    assert!(rows.is_empty());
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0
    );
}

#[tokio::test]
async fn pbv3_mixed_valid_invalid_batch_is_atomic_with_no_debug_or_persisted_effect() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let user_token = "018f6b5e-4d3c-7a21-8b9c-0123456789ab";

    let response = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({
            "events": [
                {
                    "eventType": "click",
                    "eventName": "Would otherwise persist",
                    "index": "tenant__products",
                    "queryID": "0123456789abcdef0123456789abcdef",
                    "objectIDs": ["sku-1"],
                    "positions": [1],
                    "userToken": user_token
                },
                {
                    "eventType": "click",
                    "eventName": "Invalid missing positions",
                    "index": "tenant__products",
                    "queryID": "abcdef0123456789abcdef0123456789",
                    "objectIDs": ["sku-2"],
                    "userToken": user_token
                }
            ]
        }),
    )
    .await;
    assert_rejected_event_status(response.status());
    assert!(
        collector
            .get_debug_events(10, None, None, None, None, None)
            .is_empty(),
        "an atomically rejected request must not enter the debugger"
    );
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events("tenant__products", "SELECT event_name FROM events")
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "an atomically rejected request persisted rows"
    );
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0,
        "an atomically rejected request must not increment analytics metrics"
    );
}

#[tokio::test]
async fn pbv3_index_restrictions_and_low_cap_reject_before_event_effects() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let key_store = Arc::new(KeyStore::load_or_create(
        &tmp.path().join("keys"),
        "admin-key",
    ));
    let scoped_key = pbv3_key(&key_store, vec!["tenant-a".to_string()], 0);
    let limited_key = pbv3_key(&key_store, vec!["tenant-a".to_string()], 1);
    let app = pbv3_production_app(&tmp, Arc::clone(&collector), key_store);
    let user_token = "018f6b5e-4d3c-7a21-8b9c-0123456789ab";
    let click = |event_name: &str, index: &str, object_id: &str| {
        json!({
            "eventType": "click",
            "eventName": event_name,
            "index": index,
            "queryID": "0123456789abcdef0123456789abcdef",
            "objectIDs": [object_id],
            "positions": [1],
            "userToken": user_token
        })
    };
    let purchase = |event_name: &str, index: &str, object_id: &str| {
        json!({
            "eventType": "conversion",
            "eventSubtype": "purchase",
            "eventName": event_name,
            "index": index,
            "objectIDs": [object_id],
            "objectData": [{
                "queryID": "abcdef0123456789abcdef0123456789",
                "price": 12.5,
                "quantity": 1
            }],
            "value": 12.5,
            "currency": "USD",
            "userToken": user_token
        })
    };

    let same_index = pbv3_authed_event_request(
        &app,
        &scoped_key,
        json!({
            "events": [
                click("Same-index accepted", "tenant-a", "a-1"),
                purchase("Same-index purchase", "tenant-a", "a-1")
            ]
        }),
    )
    .await;
    assert_eq!(same_index.status(), StatusCode::OK);

    let mixed_index = pbv3_authed_event_request(
        &app,
        &scoped_key,
        json!({
            "events": [
                click("Mixed allowed", "tenant-a", "a-2"),
                click("Mixed forbidden", "tenant-b", "b-1")
            ]
        }),
    )
    .await;
    assert_eq!(mixed_index.status(), StatusCode::FORBIDDEN);

    let within_cap = pbv3_authed_event_request(
        &app,
        &limited_key,
        json!({"events": [click("Rate accepted", "tenant-a", "a-3")]}),
    )
    .await;
    assert_eq!(within_cap.status(), StatusCode::OK);
    let over_cap = pbv3_authed_event_request(
        &app,
        &limited_key,
        json!({"events": [click("Rate rejected", "tenant-a", "a-4")]}),
    )
    .await;
    assert_eq!(over_cap.status(), StatusCode::TOO_MANY_REQUESTS);

    let debug_names: Vec<String> = collector
        .get_debug_events(10, None, None, None, None, None)
        .into_iter()
        .map(|event| event.event_name)
        .collect();
    assert_eq!(
        debug_names,
        vec![
            "Rate accepted".to_string(),
            "Same-index purchase".to_string(),
            "Same-index accepted".to_string()
        ]
    );
    collector.flush_all();
    let query = AnalyticsQueryEngine::new(config);
    let rows = query
        .query_events(
            "tenant-a",
            "SELECT event_name FROM events ORDER BY event_name",
        )
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![
            json!({"event_name": "Rate accepted"}),
            json!({"event_name": "Same-index accepted"}),
            json!({"event_name": "Same-index purchase"})
        ]
    );
    let forbidden_rows = query
        .query_events("tenant-b", "SELECT event_name FROM events")
        .await
        .unwrap();
    assert!(
        forbidden_rows.is_empty(),
        "the forbidden second index must have no persisted effect"
    );
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        3,
        "only the two same-index events and one within-cap event are accepted"
    );
}

/// Verify that DELETE /1/usertokens/:token returns 200 with an RFC 3339 `deletedAt` timestamp.
#[tokio::test]
async fn delete_usertoken_returns_ok_with_rfc3339_deleted_at() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let response = send_empty_request(&app, Method::DELETE, "/1/usertokens/user_123").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], json!(200));
    assert_eq!(body["message"], json!("OK"));
    let deleted_at = body["deletedAt"]
        .as_str()
        .expect("deletedAt should be an RFC3339 timestamp string");
    chrono::DateTime::parse_from_rfc3339(deleted_at)
        .expect("deletedAt should be parseable RFC3339");
}

/// Verify that GDPR delete removes the target user's events from Parquet query results while leaving other users' data intact.
#[tokio::test]
async fn delete_usertoken_purges_events_from_analytics_queries() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());

    let ingest_body = json!({
        "events": [
            {
                "eventType": "view",
                "eventName": "Viewed",
                "index": "products",
                "userToken": "delete-me",
                "objectIDs": ["obj1"]
            },
            {
                "eventType": "view",
                "eventName": "Viewed",
                "index": "products",
                "userToken": "other_user",
                "objectIDs": ["obj2"]
            }
        ]
    });
    let ingest_response = send_json_request(&app, Method::POST, "/1/events", ingest_body).await;
    assert_eq!(ingest_response.status(), StatusCode::OK);
    collector.flush_all();

    let delete_response = send_empty_request(&app, Method::DELETE, "/1/usertokens/delete-me").await;
    assert_eq!(delete_response.status(), StatusCode::OK);
    let delete_body = body_json(delete_response).await;
    let deleted_at = delete_body["deletedAt"]
        .as_str()
        .expect("deletedAt should be present");
    chrono::DateTime::parse_from_rfc3339(deleted_at)
        .expect("deletedAt should be parseable RFC3339");

    let engine = AnalyticsQueryEngine::new(config);
    let rows = engine
            .query_events(
                "products",
                "SELECT user_token, COUNT(*) as count FROM events GROUP BY user_token ORDER BY user_token",
            )
            .await
            .unwrap();

    assert!(
        !rows
            .iter()
            .any(|row| row.get("user_token") == Some(&json!("delete-me"))),
        "delete-me should be fully removed from events: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.get("user_token") == Some(&json!("other_user"))),
        "non-target users should remain present: {rows:?}"
    );
}

#[tokio::test]
async fn delete_index_usertoken_purges_only_the_exact_index_and_preserves_profile() {
    use flapjack::personalization::{PersonalizationProfile, PersonalizationProfileStore};

    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let token = "shared-user";

    let ingest_response = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({
            "events": [
                {"eventType": "view", "eventName": "A", "index": "tenant-a", "userToken": token, "objectIDs": ["a"]},
                {"eventType": "view", "eventName": "B", "index": "tenant-b", "userToken": token, "objectIDs": ["b"]}
            ]
        }),
    )
    .await;
    assert_eq!(ingest_response.status(), StatusCode::OK);
    collector.flush_all();

    let profiles = PersonalizationProfileStore::new(tmp.path());
    profiles
        .save_profile(&PersonalizationProfile {
            user_token: token.to_string(),
            last_event_at: None,
            scores: Default::default(),
        })
        .unwrap();

    let response = send_empty_request(
        &app,
        Method::DELETE,
        "/1/indexes/tenant-a/usertokens/shared-user",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["deletionScope"], "exactIndex");

    let query = AnalyticsQueryEngine::new(config);
    assert!(query
        .query_events("tenant-a", "SELECT user_token FROM events")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        query
            .query_events("tenant-b", "SELECT user_token FROM events")
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(profiles.load_profile(token).unwrap().is_some());
}

/// Verify that click events without a `positions` array are rejected with 400 or 422.
#[tokio::test]
async fn post_events_rejects_linked_click_without_positions() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "click",
            "eventName": "Product Clicked",
            "index": "products",
            "userToken": "018f6b5e-4d3c-7a21-8b9c-0123456789ab",
            "objectIDs": ["obj1"],
            "queryID": "0123456789abcdef0123456789abcdef"
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that click events are rejected when the length of `positions` does not match `objectIDs`.
#[tokio::test]
async fn post_events_rejects_click_when_positions_count_mismatches_object_ids() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "click",
            "eventName": "Product Clicked",
            "index": "products",
            "userToken": "user_123",
            "objectIDs": ["obj1", "obj2"],
            "positions": [1]
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that a click event with a valid `queryID` and matching `positions`/`objectIDs` counts is accepted.
#[tokio::test]
async fn post_events_accepts_click_with_query_id_and_matching_positions() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let query_id = "a".repeat(32);
    let body = json!({
        "events": [{
            "eventType": "click",
            "eventName": "Product Clicked",
            "index": "products",
            "userToken": "018f6b5e-4d3c-7a21-8b9c-0123456789ab",
            "objectIDs": ["obj1"],
            "positions": [1],
            "queryID": query_id
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// Verify that user tokens containing characters outside the allowed set (e.g. `@`) are rejected.
#[tokio::test]
async fn post_events_rejects_user_token_with_invalid_characters() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "view",
            "eventName": "Viewed Product",
            "index": "products",
            "userToken": "user@email.com",
            "objectIDs": ["obj1"]
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that user tokens composed of alphanumerics, hyphens, and underscores are accepted.
#[tokio::test]
async fn post_events_accepts_user_token_with_allowed_characters() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "view",
            "eventName": "Viewed Product",
            "index": "products",
            "userToken": "valid-user_123",
            "objectIDs": ["obj1"]
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// Verify that user tokens exceeding 129 characters are rejected.
#[tokio::test]
async fn post_events_rejects_user_token_longer_than_129_chars() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "view",
            "eventName": "Viewed Product",
            "index": "products",
            "userToken": "x".repeat(130),
            "objectIDs": ["obj1"]
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that `eventSubtype` is rejected on non-conversion event types such as click.
#[tokio::test]
async fn post_events_rejects_event_subtype_on_non_conversion_events() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "click",
            "eventName": "Product Clicked",
            "index": "products",
            "userToken": "user_123",
            "objectIDs": ["obj1"],
            "positions": [1],
            "eventSubtype": "addToCart"
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that unrecognized `eventSubtype` values on conversion events are rejected.
#[tokio::test]
async fn post_events_rejects_invalid_event_subtype_on_conversion_events() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "conversion",
            "eventName": "Product Purchased",
            "index": "products",
            "userToken": "user_123",
            "objectIDs": ["obj1"],
            "eventSubtype": "invalid"
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_rejected_event_status(response.status());
}

/// Verify that `eventSubtype: "purchase"` is accepted on conversion events.
#[tokio::test]
async fn post_events_accepts_purchase_event_subtype_on_conversion_events() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "conversion",
            "eventName": "Product Purchased",
            "index": "products",
            "userToken": "018f6b5e-4d3c-7a21-8b9c-0123456789ab",
            "objectIDs": ["obj1"],
            "objectData": [{
                "queryID": "0123456789abcdef0123456789abcdef",
                "price": 12.5,
                "quantity": 2
            }],
            "value": 25.0,
            "currency": "USD",
            "eventSubtype": "purchase"
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// Verify that `eventSubtype: "addToCart"` is accepted on conversion events.
#[tokio::test]
async fn post_events_accepts_add_to_cart_event_subtype_on_conversion_events() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let body = json!({
        "events": [{
            "eventType": "conversion",
            "eventName": "Product Added To Cart",
            "index": "products",
            "userToken": "user_123",
            "objectIDs": ["obj1"],
            "eventSubtype": "addToCart"
        }]
    });

    let response = send_json_request(&app, Method::POST, "/1/events", body).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn debug_endpoint_returns_empty_when_no_events() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["count"], 0);
    assert_eq!(body["events"].as_array().unwrap().len(), 0);
}

/// Verify that an atomically rejected batch publishes no Event Debugger entries.
#[tokio::test]
async fn debug_endpoint_omits_atomically_rejected_batch() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let ingest_body = json!({
        "events": [
            {
                "eventType": "view",
                "eventName": "Viewed Product",
                "index": "products",
                "userToken": "user_abc",
                "objectIDs": ["obj1"]
            },
            {
                "eventType": "bogus",
                "eventName": "Bad Event",
                "index": "products",
                "userToken": "user_xyz",
                "objectIDs": ["obj2"]
            }
        ]
    });
    let resp = send_json_request(&app, Method::POST, "/1/events", ingest_body).await;
    assert_rejected_event_status(resp.status());

    let debug_resp = send_empty_request(&app, Method::GET, "/1/events/debug").await;
    assert_eq!(debug_resp.status(), StatusCode::OK);
    let body = body_json(debug_resp).await;
    assert_eq!(body["count"], 0);
    assert!(body["events"].as_array().unwrap().is_empty());
}

/// Verify that the debug endpoint correctly filters events by `index` and `status` query parameters.
#[tokio::test]
async fn debug_endpoint_filters_by_index_and_status() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let ingest_body = json!({
        "events": [
            {
                "eventType": "view",
                "eventName": "V1",
                "index": "products",
                "userToken": "user_a",
                "objectIDs": ["o1"]
            },
            {
                "eventType": "view",
                "eventName": "V2",
                "index": "orders",
                "userToken": "user_b",
                "objectIDs": ["o2"]
            }
        ]
    });
    send_json_request(&app, Method::POST, "/1/events", ingest_body).await;

    // Filter by index
    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?index=products").await;
    let body = body_json(resp).await;
    assert_eq!(body["count"], 1);
    assert_eq!(body["events"][0]["index"], "products");

    // Filter by status=ok (both are valid)
    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?status=ok").await;
    let body = body_json(resp).await;
    assert_eq!(body["count"], 2);

    // Filter by status=error (none are errors)
    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?status=error").await;
    let body = body_json(resp).await;
    assert_eq!(body["count"], 0);
}

/// Verify that an unrecognized `status` filter value returns 400 with a descriptive error.
#[tokio::test]
async fn debug_endpoint_rejects_invalid_status_filter() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?status=invalid").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = body_json(resp).await;
    let message = body["message"]
        .as_str()
        .expect("error body should include message");
    assert!(
        message.contains("status"),
        "expected status validation message, got: {message}"
    );
}

/// Verify that `from` and `until` query parameters filter debug events to the specified millisecond time window.
#[tokio::test]
async fn debug_endpoint_filters_by_time_range() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let base = chrono::Utc::now().timestamp_millis() - 10_000;
    let ingest_body = json!({
        "events": [
            {
                "eventType": "view",
                "eventName": "older",
                "index": "products",
                "userToken": "user_a",
                "objectIDs": ["o1"],
                "timestamp": base
            },
            {
                "eventType": "view",
                "eventName": "middle",
                "index": "products",
                "userToken": "user_a",
                "objectIDs": ["o2"],
                "timestamp": base + 1_000
            },
            {
                "eventType": "view",
                "eventName": "newer",
                "index": "products",
                "userToken": "user_a",
                "objectIDs": ["o3"],
                "timestamp": base + 2_000
            }
        ]
    });
    let post_resp = send_json_request(&app, Method::POST, "/1/events", ingest_body).await;
    assert_eq!(post_resp.status(), StatusCode::OK);

    let resp = send_empty_request(
        &app,
        Method::GET,
        &format!(
            "/1/events/debug?from={}&until={}",
            base + 1_000,
            base + 2_000
        ),
    )
    .await;
    let status = resp.status();
    let body = body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "unexpected response body: {body}");
    assert_eq!(body["count"], 2);
    let names: Vec<String> = body["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["eventName"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"middle".to_string()));
    assert!(names.contains(&"newer".to_string()));
    assert!(!names.contains(&"older".to_string()));
}

/// Verify that `from` greater than `until` returns 400 with a time-range validation error.
#[tokio::test]
async fn debug_endpoint_rejects_invalid_time_range() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?from=2000&until=1000").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = body_json(resp).await;
    let message = body["message"]
        .as_str()
        .expect("error body should include message");
    assert!(
        message.contains("from"),
        "expected time-range validation message, got: {message}"
    );
}

/// Verify that `limit=0` returns 400 since the minimum allowed limit is 1.
#[tokio::test]
async fn debug_endpoint_rejects_zero_limit() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?limit=0").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = body_json(resp).await;
    let message = body["message"]
        .as_str()
        .expect("error body should include message");
    assert!(
        message.contains("limit"),
        "expected limit validation message, got: {message}"
    );
}

/// Verify that a non-numeric `limit` value returns 400 with a limit validation error.
#[tokio::test]
async fn debug_endpoint_rejects_non_numeric_limit() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?limit=abc").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = body_json(resp).await;
    let message = body["message"]
        .as_str()
        .expect("error body should include message");
    assert!(
        message.contains("limit"),
        "expected limit validation message, got: {message}"
    );
}

/// Verify that a negative `limit` value returns 400 with a limit validation error.
#[tokio::test]
async fn debug_endpoint_rejects_negative_limit() {
    let tmp = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
    let app = app_router(collector);

    let resp = send_empty_request(&app, Method::GET, "/1/events/debug?limit=-1").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = body_json(resp).await;
    let message = body["message"]
        .as_str()
        .expect("error body should include message");
    assert!(
        message.contains("limit"),
        "expected limit validation message, got: {message}"
    );
}

#[path = "insights_tests_gdpr.rs"]
mod gdpr;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_receipt_precedes_reservation_and_ignores_customer_clock() {
    use std::time::Duration;
    let root = TempDir::new().unwrap();
    let config = test_analytics_config(&root);
    let collector = AnalyticsCollector::new(config.clone());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(std::sync::Barrier::new(2));
    let signal = Arc::clone(&entered);
    let wait = Arc::clone(&release);
    let _hook = reservation_test_hook::set(
        &collector,
        Arc::new(move || {
            signal.notify_one();
            wait.wait();
        }),
    );
    let request: InsightsRequest = serde_json::from_value(json!({"events":[{
        "eventType":"view","eventName":"Viewed","index":"docs","userToken":"receipt-user",
        "objectIDs":["a"],"timestamp":chrono::Utc::now().timestamp_millis()-1000,"receivedAtMs":1
    }]}))
    .unwrap();
    let before = chrono::Utc::now().timestamp_millis();
    let recording = Arc::clone(&collector);
    let task = tokio::spawn(async move {
        post_events(
            State(recording),
            None,
            None,
            None,
            None,
            HeaderMap::new(),
            Json(request),
        )
        .await
    });
    entered.notified().await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let cutoff = chrono::Utc::now().timestamp_millis();
    release.wait();
    assert_eq!(task.await.unwrap().unwrap().status(), StatusCode::OK);
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events("docs", "SELECT received_at_ms FROM events")
        .await
        .unwrap();
    let receipt = rows[0]["received_at_ms"].as_i64().unwrap();
    assert!(receipt>=before && receipt<cutoff,"receipt must precede reservation, not be assigned after validation: {receipt}, {before}, {cutoff}");
}

#[tokio::test]
async fn cutoff_apply_drains_an_ingress_request_waiting_for_its_recording_owner() {
    use std::{future::Future, task::Poll, time::Duration};
    let root = TempDir::new().unwrap();
    let config = test_analytics_config(&root);
    let prefix = "0123456789abcdef0123456789abcde0_";
    let index = format!("{prefix}docs");
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant(&index).unwrap();
    let collector = AnalyticsCollector::new(config.clone());
    state
        .manager
        .set_analytics_collector(Arc::clone(&collector));
    let cache = Arc::new(IdempotencyCache::new(Duration::from_secs(60)));
    let request:InsightsRequest=serde_json::from_value(json!({"events":[{"eventType":"view","eventName":"Viewed","index":index,"userToken":"drained-user","objectIDs":["a"]}]})).unwrap();
    let scope = event_idempotency_scope(&request.events);
    let owner = event_idempotency_lock("drain-ingress-test", &scope, "drained-key")
        .lock()
        .await;
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-algolia-application-id",
        "drain-ingress-test".parse().unwrap(),
    );
    headers.insert(IDEMPOTENCY_HEADER, "drained-key".parse().unwrap());
    let mut response = Box::pin(post_events(
        State(Arc::clone(&collector)),
        None,
        None,
        None,
        Some(Extension(cache)),
        headers,
        Json(request),
    ));
    std::future::poll_fn(|cx| {
        assert!(response.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let cutoff = chrono::Utc::now().timestamp_millis();
    let deletion=serde_json::from_value(json!({"operation":"apply","customerPrefix":prefix,"deletion":{"userToken":"drained-user","indexes":[index],"cutoffMs":cutoff}})).unwrap();
    let mut deletion = Box::pin(
        crate::handlers::internal_user_deletion::user_token_deletion(
            State(GdprDeleteState {
                analytics_collector: Arc::clone(&collector),
                profile_store_base_path: root.path().to_path_buf(),
                gdpr_notifier: None,
            }),
            Json(deletion),
        ),
    );
    assert!(tokio::time::timeout(Duration::from_secs(1),deletion.as_mut()).await.is_err(),"Apply acknowledged while an earlier-receipt request was still waiting for native admission");
    drop(owner);
    assert_eq!(response.await.unwrap().status(), StatusCode::OK);
    assert!(deletion.await.is_ok(), "drained deletion did not finish");
    collector.flush_all();
    assert!(
        AnalyticsQueryEngine::new(config)
            .query_events(&index, "SELECT * FROM events")
            .await
            .unwrap()
            .is_empty(),
        "an in-flight earlier receipt reappeared after Apply acknowledged"
    );
}

#[tokio::test]
async fn insight_deletion_admission_refuses_excess_without_waiting_for_disk() {
    let root = TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(test_analytics_config(&root));
    let _deletion = collector.insight_request_gate().write_owned().await;
    let request=serde_json::from_value(json!({"events":[{"eventType":"view","eventName":"Viewed","index":"docs","userToken":"refused-user","objectIDs":["a"]}]})).unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        post_events(
            State(collector),
            None,
            None,
            None,
            None,
            HeaderMap::new(),
            Json(request),
        ),
    )
    .await
    .expect("event ingress waited behind deletion disk work")
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_json(response).await,
        json!({"status":503,"message":"Event deletion is in progress. Repeat the request."})
    );
}

mod gate_progress {
    use super::*;
    use flapjack::analytics::{hold_index_read_for_test, operation_counts_for_test};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn concurrent_user_token_purges_leave_runtime_workers_available() {
        isolated_gate_control(false);
    }

    #[test]
    fn concurrent_insight_thresholds_leave_runtime_workers_available() {
        isolated_gate_control(true);
    }

    fn isolated_gate_control(threshold: bool) {
        const CHILD: &str = "FLAPJACK_ANALYTICS_CALLER_GATE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            gate_control(threshold);
            return;
        }
        let name = if threshold {
            "concurrent_insight_thresholds_leave_runtime_workers_available"
        } else {
            "concurrent_user_token_purges_leave_runtime_workers_available"
        };
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("handlers::insights::tests::gate_progress::{name}"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            stdout.contains("running 1 test"),
            "child must select its control: {stdout}"
        );
        assert!(
            child.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
    }

    fn event_json() -> serde_json::Value {
        json!({
            "eventType": "click", "eventName": "gate control", "index": "docs",
            "userToken": "gate-user", "objectIDs": ["a"], "positions": [1]
        })
    }

    fn event() -> InsightEvent {
        serde_json::from_value(event_json()).unwrap()
    }

    fn wait_for_writer(config: &AnalyticsConfig) {
        let until = Instant::now() + Duration::from_secs(5);
        while operation_counts_for_test(config, "docs").1 != 1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            operation_counts_for_test(config, "docs"),
            (1, 1, false),
            "one real mutation must be waiting behind the reader"
        );
    }

    fn gate_control(threshold: bool) {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        assert_eq!(
            config.flush_size, 10_000,
            "exercise the production default threshold"
        );
        let collector = AnalyticsCollector::new(config.clone());
        std::fs::create_dir_all(config.events_dir("docs")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let flush_loop = threshold.then(|| runtime.spawn(Arc::clone(&collector).run_flush_loop()));
        if threshold {
            runtime.block_on(collector.wait_for_periodic_flush_start_for_test());
        }
        let (admitted_tx, admitted_rx) = mpsc::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (reader_tx, reader_rx) = mpsc::channel();
        let reader_config = config.clone();
        runtime.spawn(async move {
            let guard = hold_index_read_for_test(&reader_config, "docs")
                .await
                .unwrap();
            admitted_tx.send(()).unwrap();
            let _ = release_rx.await;
            drop(guard);
            let _ = reader_tx.send(());
        });
        admitted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let entered = Arc::new(AtomicUsize::new(0));
        let app = app_router(Arc::clone(&collector)).layer(axum::middleware::from_fn({
            let entered = Arc::clone(&entered);
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                entered.fetch_add(1, Ordering::SeqCst);
                async move { next.run(request).await }
            }
        }));
        let (done_tx, done_rx) = mpsc::channel();
        for n in 0..2 {
            if threshold {
                // The first flush has taken its buffer before waiting. Give the
                // second real request its own complete threshold crossing.
                for _ in 0..config.flush_size - 1 {
                    collector.record_insight(event());
                }
            }
            let app = app.clone();
            let done = done_tx.clone();
            runtime.spawn(async move {
                let request = if threshold {
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/1/events")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"events": [event_json()]}).to_string()))
                        .unwrap()
                } else {
                    axum::http::Request::builder()
                        .method("DELETE")
                        .uri(format!("/1/indexes/docs/usertokens/user-{n}"))
                        .body(Body::empty())
                        .unwrap()
                };
                let response = app.oneshot(request).await.unwrap();
                let _ = done.send(response.status());
            });
            if n == 0 {
                wait_for_writer(&config);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while entered.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Let the second request reach publication's existing synchronous lock.
        std::thread::sleep(Duration::from_millis(50));
        let (probe_tx, probe_rx) = mpsc::channel();
        runtime.spawn(async move {
            let _ = probe_tx.send(());
        });
        let responsive = probe_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let _ = release_tx.send(());
        let reader_finished = reader_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let statuses: Vec<_> = (0..2)
            .filter_map(|_| done_rx.recv_timeout(Duration::from_secs(2)).ok())
            .collect();
        if let Some(flush_loop) = flush_loop {
            collector.shutdown();
            runtime.block_on(flush_loop).unwrap();
        }
        runtime.shutdown_background();
        assert_eq!(entered.load(Ordering::SeqCst), 2);
        assert!(
            responsive,
            "both runtime workers were parked by analytics callers"
        );
        assert!(
            reader_finished,
            "the analytics reader could not finish on a runtime worker"
        );
        assert_eq!(statuses, vec![StatusCode::OK, StatusCode::OK]);
        assert_eq!(operation_counts_for_test(&config, "docs"), (0, 0, false));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_purge_keeps_request_and_profile_permits_until_completion() {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        std::fs::create_dir_all(config.events_dir("docs")).unwrap();
        let collector = AnalyticsCollector::new(config.clone());
        let reader = hold_index_read_for_test(&config, "docs").await.unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let fence = crate::pause_registry::GlobalMutationFence::open(&data).unwrap();
        let permit = fence.admit_mutation().await.unwrap();
        let app = app_router(collector);
        let deletion = tokio::spawn(crate::pause_registry::scope_request_mutation(
            permit,
            async move {
                app.oneshot(
                    axum::http::Request::builder()
                        .method("DELETE")
                        .uri("/1/usertokens/cancel-user")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while operation_counts_for_test(&config, "docs").1 != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("purge must reach the held reader");
        deletion.abort();
        assert!(tokio::time::timeout(Duration::from_secs(2), deletion)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
        let acquiring = fence.clone();
        let mut acquire =
            tokio::spawn(async move { acquiring.acquire("purge-cancellation").await });
        let store = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
        let probe = store.user_operation_probe_for_test("cancel-user").unwrap();
        assert_eq!(probe.admission_count(), 1);
        let mut next_profile_operation =
            tokio::spawn(async move { store.begin_user_operation("cancel-user").await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while probe.admission_count() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("second profile operation must actually seek admission");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut acquire)
                .await
                .is_err(),
            "release fence must wait for the detached purge"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut next_profile_operation)
                .await
                .is_err(),
            "the profile operation must remain ordered behind the detached purge"
        );
        drop(reader);
        tokio::time::timeout(Duration::from_secs(2), acquire)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let guard = tokio::time::timeout(Duration::from_secs(2), next_profile_operation)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(guard);
        assert_eq!(operation_counts_for_test(&config, "docs"), (0, 0, false));
    }

    #[test]
    fn concurrent_same_key_event_requests_record_once() {
        isolated_event_retry_control(false);
    }

    #[test]
    fn cancelled_event_request_and_same_key_retry_record_once() {
        isolated_event_retry_control(true);
    }

    fn isolated_event_retry_control(cancel_first: bool) {
        const CHILD: &str = "FLAPJACK_EVENT_RETRY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            same_key_event_control(cancel_first);
            return;
        }
        let name = if cancel_first {
            "cancelled_event_request_and_same_key_retry_record_once"
        } else {
            "concurrent_same_key_event_requests_record_once"
        };
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("handlers::insights::tests::gate_progress::{name}"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            stdout.contains("running 1 test"),
            "child must select its control: {stdout}"
        );
        assert!(
            child.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
    }

    fn same_key_event_control(cancel_first: bool) {
        use std::future::Future;
        use std::task::Poll;
        let tmp = TempDir::new().unwrap();
        let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
        let cache = Arc::new(crate::idempotency::IdempotencyCache::new(
            Duration::from_secs(60),
        ));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let config = test_analytics_config(&tmp);
        std::fs::create_dir_all(config.events_dir("docs")).unwrap();
        let reader = runtime
            .block_on(flapjack::analytics::hold_index_read_for_test(
                &config, "docs",
            ))
            .unwrap();
        let purge_collector = Arc::clone(&collector);
        let purge = std::thread::spawn(move || purge_collector.purge_user_token("blocking-user"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while operation_counts_for_test(&config, "docs") != (1, 1, false) {
            assert!(
                std::time::Instant::now() < deadline,
                "purge did not reach its disk admission"
            );
            std::thread::yield_now();
        }
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            blocked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        blocked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (polled_tx, polled_rx) = mpsc::channel();
        let app = Router::new().route(
            "/1/events",
            post({
                let collector = Arc::clone(&collector);
                let cache = Arc::clone(&cache);
                move |headers: HeaderMap, Json(body): Json<InsightsRequest>| {
                    let collector = Arc::clone(&collector);
                    let cache = Arc::clone(&cache);
                    let polled = polled_tx.clone();
                    async move {
                        let mut handler = Box::pin(post_events(
                            State(collector),
                            None,
                            None,
                            None,
                            Some(Extension(cache)),
                            headers,
                            Json(body),
                        ));
                        // Poll through the real handler's first scheduling point.
                        // Its native recorder waits behind a held GDPR mutation;
                        // the retry must wait on its key owner instead.
                        std::future::poll_fn(|cx| {
                            assert!(handler.as_mut().poll(cx).is_pending());
                            polled.send(()).unwrap();
                            Poll::Ready(())
                        })
                        .await;
                        handler.await
                    }
                }
            }),
        );
        let request = || {
            Request::builder()
                .method("POST")
                .uri("/1/events")
                .header("content-type", "application/json")
                .header("x-algolia-application-id", "same-app")
                .header(crate::idempotency::IDEMPOTENCY_HEADER, "same-event")
                .body(Body::from(json!({"events":[event_json()]}).to_string()))
                .unwrap()
        };
        let mut first = Some(runtime.spawn(app.clone().oneshot(request())));
        polled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if cancel_first {
            first.as_ref().unwrap().abort();
            assert!(runtime
                .block_on(first.take().unwrap())
                .unwrap_err()
                .is_cancelled());
        }
        let retry = runtime.spawn(app.oneshot(request()));
        polled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(reader);
        purge.join().unwrap().unwrap();
        release_tx.send(()).unwrap();
        runtime.block_on(blocker).unwrap();
        let first = first.map(|task| runtime.block_on(task).unwrap().unwrap());
        let retry = runtime.block_on(retry).unwrap().unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            1,
            "one accepted click despite a concurrent or canceled retry"
        );
        assert_eq!(
            collector
                .get_debug_events(10, Some("docs"), None, None, None, None)
                .len(),
            1
        );
        assert_eq!(retry.headers()["x-flapjack-idempotency-replayed"], "true");
        let retry_bytes = runtime
            .block_on(axum::body::to_bytes(retry.into_body(), usize::MAX))
            .unwrap();
        if let Some(first) = first {
            assert_eq!(first.status(), StatusCode::OK);
            assert!(first
                .headers()
                .get("x-flapjack-idempotency-replayed")
                .is_none());
            let first_bytes = runtime
                .block_on(axum::body::to_bytes(first.into_body(), usize::MAX))
                .unwrap();
            assert_eq!(retry_bytes, first_bytes);
        }
        let scope = crate::idempotency::event_index_set_segment(["docs"]);
        let stored = cache
            .lookup_scoped("same-app", &scope, "same-event")
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.body, retry_bytes,
            "replay keeps the exact stored response bytes"
        );
        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}
