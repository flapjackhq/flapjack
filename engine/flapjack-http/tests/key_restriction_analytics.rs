//! Request restrictions must not be persisted as customer analytics filters.
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use base64::Engine as _;
use dashmap::DashMap;
use flapjack::analytics::{AnalyticsCollector, AnalyticsConfig, AnalyticsQueryEngine};
use flapjack::types::Document;
use flapjack::{
    dictionaries::manager::DictionaryManager, recommend::RecommendConfig, IndexManager,
};
use flapjack_http::{
    handlers::metrics::MetricsState,
    handlers::migration::{MigrationJobRunner, DEFAULT_ASYNC_MIGRATION_CAPACITY},
    handlers::AppState,
    idempotency::IdempotencyCache,
    pause_registry::PausedIndexes,
    usage_middleware::TenantUsageCounters,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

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

#[tokio::test]
async fn forced_text_is_absent_from_persisted_search_analytics() {
    let tmp = TempDir::new().unwrap();
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: tmp.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 1000,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    flapjack::analytics::init_global_collector(Arc::clone(&collector));
    let state = make_state(&tmp);
    state.manager.create_tenant("analytics-keys").unwrap();
    flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["scope".into(), "region".into()],
        ..Default::default()
    }
    .save(tmp.path().join("analytics-keys/settings.json"))
    .unwrap();
    state.manager.invalidate_settings_cache("analytics-keys");
    state
        .manager
        .add_documents_sync(
            "analytics-keys",
            vec![Document::from_json(
                &json!({"objectID":"a","title":"trail","scope":"private_marker","region":"us"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    let app = Router::new()
        .route(
            "/1/indexes/:index/query",
            post(flapjack_http::handlers::search),
        )
        .with_state(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/1/indexes/analytics-keys/query")
                .header("content-type", "application/json")
                .header(
                    "x-flapjack-forced-filters",
                    base64::engine::general_purpose::STANDARD
                        .encode(serde_json::to_vec(&["scope:private_marker"]).unwrap()),
                )
                .body(Body::from(
                    json!({"query":"trail","filters":"region:us"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nbHits"], 1);
    collector.flush_searches();
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let saved = AnalyticsQueryEngine::new(config)
        .top_filters("analytics-keys", &day, &day, 20)
        .await
        .unwrap();
    assert_eq!(
        saved["filters"].as_array().unwrap().len(),
        1,
        "actual persisted row: {saved}"
    );
    assert_eq!(saved["filters"][0]["attribute"], "region:us");
    assert_eq!(saved["filters"][0]["count"], 1);
    assert!(!saved.to_string().contains("private_marker"));
}
