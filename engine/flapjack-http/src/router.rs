//! Stub summary for engine/flapjack-http/src/router.rs.
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{DefaultBodyLimit, Extension},
    http::{header, HeaderName, HeaderValue, Method, Request, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Router,
};
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

use crate::api_profile::{
    is_paid_beta_v3_customer_path, is_paid_beta_v4_customer_path, is_paid_beta_v5_customer_path,
    ApiProfile,
};
use crate::auth::{
    authenticate_and_authorize, request_application_id, route_policy,
    session::{DashboardSessionStore, SessionStoreError},
    AuthenticatedAppId, KeyStore, RateLimiter, ReplicationPeerCredential, RouteEffect,
};
use crate::handlers;
use crate::handlers::analytics;
use crate::handlers::insights::GdprDeleteState;
use crate::handlers::migration::{
    acknowledge_algolia_migration_http, cancel_algolia_migration_http, cancel_bulk_replace_http,
    get_algolia_migration_status_http, get_bulk_replace_status_http, list_source_indexes_http,
    preview_algolia_migration_http, resume_algolia_migration_http, submit_algolia_migration_http,
    submit_bulk_replace_http, submit_privacy_scrub_http, AsyncMigrationSourceProvider,
};
use crate::handlers::{
    add_documents, add_record_auto_id, append_security_source, batch_search, browse_index,
    chat_index, clear_index, clear_rules, clear_synonyms, compact_index, create_index,
    delete_by_query, delete_index, delete_object, delete_rule, delete_security_source,
    delete_synonym, get_object, get_objects, get_rule, get_security_sources, get_synonym, get_task,
    get_task_for_index, health, list_algolia_indexes, list_indices, migrate_from_algolia,
    operation_index, partial_update_object, put_object, query_suggestions, read_move_request,
    ready, replace_security_sources, save_rule, save_rules, save_synonym, save_synonyms, search,
    search_facet_values, search_get, search_rules, search_synonyms, AppState,
};
use crate::handlers::{dashboard::dashboard_handler, internal, metrics};
use crate::latency_middleware::observe_request_latency;
use crate::middleware::{
    allow_private_network, ensure_json_errors, normalize_content_type, request_id_middleware,
    TrustedProxyMatcher,
};
use crate::openapi::documented_openapi;
use crate::security_sources::SecuritySourcesMatcher;
use crate::startup::CorsMode;
use flapjack::analytics::AnalyticsCollector;

pub struct RouterConfig {
    pub cors_mode: CorsMode,
    pub disable_dashboard: bool,
    pub replication_api_key: Option<String>,
    pub api_profile: ApiProfile,
}

pub(crate) const DEFAULT_CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
const CONTENT_SECURITY_POLICY_ENV: &str = "FLAPJACK_CONTENT_SECURITY_POLICY";
const REFERRER_POLICY_VALUE: &str = "no-referrer";
const PERMISSIONS_POLICY: HeaderName = HeaderName::from_static("permissions-policy");
const PERMISSIONS_POLICY_VALUE: &str = "camera=(), microphone=(), geolocation=()";
const REQUEST_TIMEOUT_SECS_ENV: &str = "FLAPJACK_REQUEST_TIMEOUT_SECS";
const MAX_CONCURRENT_REQUESTS_ENV: &str = "FLAPJACK_MAX_CONCURRENT_REQUESTS";
const BULK_REPLACE_UPLOAD_PATH: &str = "/1/migrations/bulk-replace";
const BULK_REPLACE_TIMEOUT_MULTIPLIER: u32 = 6;
pub(crate) const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;
pub(crate) const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 1024;
#[cfg(feature = "fault-injection")]
pub(crate) const FAULT_SLEEP_LOG_MARKER: &str = "FLAPJACK_FAULT_SLEEP_STARTED";
#[cfg(feature = "fault-injection")]
pub(crate) const FAULT_SLEEP_DURATION: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct SecurityHeaderPolicy {
    content_security_policy: HeaderValue,
}

#[derive(Clone, Copy)]
struct ResourceBounds {
    request_timeout: Duration,
    max_concurrent_requests: usize,
}

impl ResourceBounds {
    fn from_env() -> Self {
        Self {
            request_timeout: Duration::from_secs(request_timeout_secs_from_value(
                std::env::var(REQUEST_TIMEOUT_SECS_ENV).ok().as_deref(),
            )),
            max_concurrent_requests: max_concurrent_requests_from_value(
                std::env::var(MAX_CONCURRENT_REQUESTS_ENV).ok().as_deref(),
            ),
        }
    }
}

impl SecurityHeaderPolicy {
    fn from_env() -> Self {
        Self {
            content_security_policy: content_security_policy_from_value(
                std::env::var(CONTENT_SECURITY_POLICY_ENV).ok().as_deref(),
            ),
        }
    }
}

/// Constructs the full Axum router: mounts all route groups (index CRUD, search,
/// keys, analytics, experiments, internal ops), applies middleware, and attaches
/// the dashboard and OpenAPI/Swagger UI.
pub fn build_router(
    state: Arc<AppState>,
    key_store: Option<Arc<KeyStore>>,
    analytics_collector: Arc<AnalyticsCollector>,
    trusted_proxy_matcher: Arc<TrustedProxyMatcher>,
    data_dir: &Path,
    config: RouterConfig,
) -> Router {
    build_router_with_resource_bounds(
        state,
        key_store,
        analytics_collector,
        trusted_proxy_matcher,
        data_dir,
        config,
        ResourceBounds::from_env(),
    )
}

fn build_router_with_resource_bounds(
    state: Arc<AppState>,
    key_store: Option<Arc<KeyStore>>,
    analytics_collector: Arc<AnalyticsCollector>,
    trusted_proxy_matcher: Arc<TrustedProxyMatcher>,
    data_dir: &Path,
    config: RouterConfig,
    resource_bounds: ResourceBounds,
) -> Router {
    config
        .api_profile
        .validate_auth_enabled(key_store.is_some())
        .unwrap_or_else(|error| panic!("invalid API profile configuration: {error}"));
    let config = RouterConfig {
        disable_dashboard: config.disable_dashboard
            || matches!(
                config.api_profile,
                ApiProfile::PaidBetaV1
                    | ApiProfile::PaidBetaV3
                    | ApiProfile::PaidBetaV4
                    | ApiProfile::PaidBetaV5
            ),
        ..config
    };
    let authentication = key_store.clone().map(|key_store| {
        AuthenticationOwners::open(key_store, data_dir)
            .unwrap_or_else(|error| panic!("failed to open dashboard session store: {error}"))
    });
    let auth_enabled = authentication.is_some();
    let app = Router::new()
        .merge(build_health_routes(state.clone()))
        .merge(build_dashboard_session_routes(auth_enabled))
        .merge(build_key_routes(key_store.clone()))
        .merge(build_protected_routes(
            state.clone(),
            data_dir,
            auth_enabled,
        ))
        .merge(build_analytics_routes(
            state.clone(),
            Arc::clone(&analytics_collector),
        ))
        .merge(build_experiments_routes(state.clone()))
        .merge(build_insights_routes(
            analytics_collector,
            Arc::clone(&state.idempotency_cache),
            data_dir,
            state.notification_service.clone(),
            auth_enabled,
        ))
        .merge(build_internal_routes(
            state.clone(),
            auth_enabled,
            config.api_profile,
        ));

    let app = if config.disable_dashboard {
        app
    } else {
        app.merge(build_swagger_routes(auth_enabled))
            .route("/dashboard/", get(dashboard_handler))
            .nest("/dashboard", Router::new().fallback(get(dashboard_handler)))
    };

    apply_middleware(
        app.layer(middleware::from_fn_with_state(
            state.clone(),
            crate::ha_log::scope_guard,
        )),
        state,
        trusted_proxy_matcher,
        authentication,
        &config,
        resource_bounds,
    )
}

// Use Swagger's framework-independent asset server: its Axum adapter now targets
// Axum 0.8, while the application's public HTTP contract remains on Axum 0.7.
fn build_swagger_routes(auth_enabled: bool) -> Router {
    let openapi = documented_openapi(auth_enabled);
    let config = Arc::new(utoipa_swagger_ui::Config::new(["/api-docs/openapi.json"]));
    let assets = get(serve_swagger_asset).layer(Extension(config));
    Router::new()
        .route(
            "/api-docs/openapi.json",
            get(move || async move { axum::Json(openapi) }),
        )
        .route(
            "/swagger-ui",
            get(|| async { axum::response::Redirect::to("/swagger-ui/") }),
        )
        .route("/swagger-ui/", assets.clone())
        .route("/swagger-ui/*rest", assets)
}

async fn serve_swagger_asset(
    path: Option<axum::extract::Path<String>>,
    Extension(config): Extension<Arc<utoipa_swagger_ui::Config<'static>>>,
) -> Response {
    let path = path.as_ref().map(|path| path.0.as_str()).unwrap_or("");
    match utoipa_swagger_ui::serve(path, config) {
        Ok(Some(file)) => (
            [(header::CONTENT_TYPE, file.content_type)],
            file.bytes.into_owned(),
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "Failed to serve Swagger asset");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The credential owners the auth layer needs, held together so the layer can never be
/// applied with one of them missing — a half-configured pair would silently drop
/// authentication for every route rather than fail loudly.
struct AuthenticationOwners {
    key_store: Arc<KeyStore>,
    session_store: Arc<DashboardSessionStore>,
}

impl AuthenticationOwners {
    /// Dashboard sessions persist under the data directory alongside the rest of the
    /// single-binary state, so a restart does not log the operator out. An unopenable
    /// store fails startup rather than degrading to sessions that vanish on restart.
    fn open(key_store: Arc<KeyStore>, data_dir: &Path) -> Result<Self, SessionStoreError> {
        let session_store = DashboardSessionStore::open(data_dir, &key_store.admin_key_value())?;
        Ok(Self {
            key_store,
            session_store: Arc::new(session_store),
        })
    }
}

fn build_dashboard_session_routes(auth_enabled: bool) -> Router {
    if !auth_enabled {
        return Router::new();
    }
    Router::new().route(
        "/1/dashboard/session",
        post(handlers::dashboard_session::exchange_dashboard_session)
            .delete(handlers::dashboard_session::logout_dashboard_session),
    )
}

fn build_health_routes(state: Arc<AppState>) -> Router {
    build_public_health_routes()
        .route("/metrics", get(metrics::metrics_handler))
        .with_state(state)
}

/// Build the shared public health routes that must remain auth-free in both
/// production and integration-test helper routers.
pub fn build_public_health_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(ready))
}

/// Builds API key management routes (CRUD for keys), skipped if auth is disabled.
fn build_key_routes(key_store: Option<Arc<KeyStore>>) -> Router {
    if let Some(store) = key_store {
        Router::new()
            .route(
                "/1/keys",
                post(handlers::create_key).get(handlers::list_keys),
            )
            .route(
                "/1/keys/:key",
                get(handlers::get_key)
                    .put(handlers::update_key)
                    .delete(handlers::delete_key),
            )
            .route("/1/keys/:key/restore", post(handlers::restore_key))
            .route(
                "/1/keys/generateSecuredApiKey",
                post(handlers::generate_secured_key),
            )
            .with_state(store)
    } else {
        Router::new()
    }
}

fn register_source_migration_routes(mut router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    for source_provider in AsyncMigrationSourceProvider::PUBLIC {
        let provider = source_provider
            .as_str()
            .expect("every public migration provider must have a route segment");
        let provider_path = format!("/1/migrations/{provider}");
        let preview_path = format!("{provider_path}/preview");
        let job_path = format!("{provider_path}/:job_id");

        router = router
            .route(
                &preview_path,
                post(preview_algolia_migration_http).layer(Extension(source_provider)),
            )
            .route(
                &provider_path,
                post(submit_algolia_migration_http).layer(Extension(source_provider)),
            )
            .route(
                &job_path,
                get(get_algolia_migration_status_http).layer(Extension(source_provider)),
            )
            .route(
                &format!("{job_path}/cancel"),
                post(cancel_algolia_migration_http).layer(Extension(source_provider)),
            )
            .route(
                &format!("{job_path}/acknowledge"),
                post(acknowledge_algolia_migration_http).layer(Extension(source_provider)),
            )
            .route(
                &format!("{job_path}/resume"),
                post(resume_algolia_migration_http).layer(Extension(source_provider)),
            )
            // The literal `list-indexes` segment sits beside the `:job_id` param
            // route; the router prefers the static segment, so job status keeps
            // resolving. `/1/migrations/` already carries the admin ACL.
            .route(
                &format!("{provider_path}/list-indexes"),
                post(list_source_indexes_http).layer(Extension(source_provider)),
            );
    }
    router
}

/// Builds all auth-protected routes: indexing, search, objects, settings, synonyms, rules.
fn build_protected_routes(state: Arc<AppState>, data_dir: &Path, auth_enabled: bool) -> Router {
    let mut protected = Router::new()
        .route("/1/indexes", post(create_index).get(list_indices))
        .route("/1/indexes/:indexName/browse", post(browse_index))
        .route("/1/indexes/:indexName/chat", post(chat_index))
        .route("/1/indexes/:indexName/clear", post(clear_index))
        .route("/1/indexes/:indexName/compact", post(compact_index))
        .route("/1/indexes/:indexName/batch", post(add_documents))
        .route("/1/indexes/:indexName/query", post(search).get(search_get))
        .route("/1/indexes/:indexName/deleteByQuery", post(delete_by_query))
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(search_facet_values),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/searchForFacetValues",
            post(search_facet_values),
        )
        .route("/1/indexes/:indexName/synonyms/:objectID", get(get_synonym))
        .route(
            "/1/indexes/:indexName/synonyms/:objectID",
            axum::routing::put(save_synonym),
        )
        .route(
            "/1/indexes/:indexName/synonyms/:objectID",
            delete(delete_synonym),
        )
        .route("/1/indexes/:indexName/synonyms/batch", post(save_synonyms))
        .route("/1/indexes/:indexName/synonyms/clear", post(clear_synonyms))
        .route(
            "/1/indexes/:indexName/synonyms/search",
            post(search_synonyms),
        )
        .route("/1/indexes/:indexName/rules/:objectID", get(get_rule))
        .route(
            "/1/indexes/:indexName/rules/:objectID",
            axum::routing::put(save_rule),
        )
        .route("/1/indexes/:indexName/rules/:objectID", delete(delete_rule))
        .route("/1/indexes/:indexName/rules/batch", post(save_rules))
        .route("/1/indexes/:indexName/rules/clear", post(clear_rules))
        .route("/1/indexes/:indexName/rules/search", post(search_rules))
        .route(
            "/1/indexes/:indexName/operation",
            post(operation_index).get(read_move_request),
        )
        .route(
            "/1/indexes/:indexName/export",
            get(handlers::snapshot::export_snapshot),
        )
        .route(
            "/1/indexes/:indexName/import",
            post(handlers::snapshot::import_snapshot),
        )
        .route(
            "/1/indexes/:indexName/snapshot",
            post(handlers::snapshot::snapshot_to_s3),
        )
        .route(
            "/1/indexes/:indexName/restore",
            post(handlers::snapshot::restore_from_s3),
        )
        .route(
            "/1/indexes/:indexName/snapshots",
            get(handlers::snapshot::list_s3_snapshots),
        )
        .route("/1/indexes/:indexName/queries", post(batch_search))
        .route("/1/indexes/:indexName/objects", post(get_objects))
        .route(
            "/1/indexes/:indexName/settings",
            get(handlers::get_settings)
                .post(handlers::set_settings)
                .put(handlers::set_settings),
        )
        .route(
            "/1/indexes/:indexName/:model/recommend/rules/batch",
            post(handlers::recommend_rules::batch_recommend_rules),
        )
        .route(
            "/1/indexes/:indexName/:model/recommend/rules/search",
            post(handlers::recommend_rules::search_recommend_rules),
        )
        .route(
            "/1/indexes/:indexName/:model/recommend/rules/:objectID",
            get(handlers::recommend_rules::get_recommend_rule)
                .put(handlers::recommend_rules::put_recommend_rule)
                .delete(handlers::recommend_rules::delete_recommend_rule),
        )
        .route(
            "/1/indexes/:indexName/:objectID/partial",
            post(partial_update_object).put(partial_update_object),
        )
        .route("/1/indexes/:indexName/:objectID", get(get_object))
        .route("/1/indexes/:indexName/:objectID", delete(delete_object))
        .route(
            "/1/indexes/:indexName/:objectID",
            axum::routing::put(put_object),
        )
        .route(
            "/1/indexes/:indexName",
            get(search_get)
                .post(add_record_auto_id)
                .delete(delete_index),
        )
        .route("/1/migrate-from-algolia", post(migrate_from_algolia))
        .route(
            "/1/migrations/bulk-replace",
            post(submit_bulk_replace_http).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/1/migrations/bulk-replace/:job_id",
            get(get_bulk_replace_status_http),
        )
        .route(
            "/1/migrations/bulk-replace/:job_id/cancel",
            post(cancel_bulk_replace_http),
        )
        .route("/1/usage/:statistic", get(handlers::usage::usage_global))
        .route(
            "/1/usage/:statistic/:indexName",
            get(handlers::usage::usage_per_index),
        )
        .route("/1/algolia-list-indexes", post(list_algolia_indexes))
        .route("/1/task/:task_id", get(get_task))
        .route("/1/tasks/:task_id", get(get_task))
        .route(
            "/1/indexes/:indexName/task/:task_id",
            get(get_task_for_index),
        )
        .route(
            "/1/configs",
            get(query_suggestions::list_configs).post(query_suggestions::create_config),
        )
        .route(
            "/1/configs/:indexName",
            get(query_suggestions::get_config)
                .put(query_suggestions::update_config)
                .delete(query_suggestions::delete_config),
        )
        .route(
            "/1/configs/:indexName/status",
            get(query_suggestions::get_status),
        )
        .route(
            "/1/configs/:indexName/build",
            post(query_suggestions::trigger_build),
        )
        .route("/1/logs/:indexName", get(query_suggestions::get_logs))
        .route(
            "/1/dictionaries/:dictionaryName/batch",
            post(handlers::dictionaries::dictionary_batch),
        )
        .route(
            "/1/dictionaries/:dictionaryName/search",
            post(handlers::dictionaries::dictionary_search),
        )
        .route(
            "/1/dictionaries/:_wildcard/settings",
            get(handlers::dictionaries::dictionary_get_settings)
                .put(handlers::dictionaries::dictionary_set_settings),
        )
        .route(
            "/1/dictionaries/:_wildcard/languages",
            get(handlers::dictionaries::dictionary_list_languages),
        )
        .route(
            "/1/security/sources",
            get(get_security_sources).put(replace_security_sources),
        )
        .route("/1/security/sources/append", post(append_security_source))
        .route(
            "/1/security/sources/:source",
            delete(delete_security_source),
        )
        .route(
            "/1/strategies/personalization",
            post(handlers::personalization::set_personalization_strategy)
                .get(handlers::personalization::get_personalization_strategy)
                .delete(handlers::personalization::delete_personalization_strategy),
        )
        .route(
            "/1/profiles/personalization/:userToken",
            get(handlers::personalization::get_user_profile),
        )
        .route(
            "/1/profiles/:userToken",
            delete(handlers::personalization::delete_user_profile),
        )
        .route(
            "/1/indexes/:_wildcard/recommendations",
            post(handlers::recommend::recommend),
        );

    protected = register_source_migration_routes(protected);

    if auth_enabled {
        protected = protected.route(
            "/1/migrations/privacy-scrub",
            post(submit_privacy_scrub_http),
        );
    }

    let protected = protected.with_state(state.clone());

    let security_sources_matcher = Arc::new(SecuritySourcesMatcher::new(data_dir));
    let protected = protected.layer(middleware::from_fn(
        move |request: axum::extract::Request, next: middleware::Next| {
            let matcher = security_sources_matcher.clone();
            async move {
                crate::security_sources::enforce_security_sources(request, next, &matcher).await
            }
        },
    ));

    protected.layer(middleware::from_fn(
        move |request: axum::extract::Request, next: middleware::Next| {
            let counters = state.usage_counters.clone();
            async move {
                crate::usage_middleware::usage_counting_layer(request, next, &counters).await
            }
        },
    ))
}

/// TODO: Document build_internal_routes.
fn build_internal_routes(
    state: Arc<AppState>,
    auth_enabled: bool,
    api_profile: ApiProfile,
) -> Router {
    let public_routes = Router::new()
        .route(
            "/.well-known/acme-challenge/:token",
            get(internal::acme_challenge),
        )
        .with_state(state.clone());

    // Internal status and capability reads remain available in no-auth mode.
    let internal_read_routes = Router::new()
        .route("/internal/status", get(internal::replication_status))
        .route("/internal/cluster/status", get(internal::cluster_status))
        .route(
            "/internal/snapshots/capability",
            get(handlers::snapshot::snapshot_capability),
        )
        .with_state(state.clone());

    // Replication read/write transport must stay reachable in no-auth HA
    // deployments (compose sets FLAPJACK_NO_AUTH=1). Mutating runtime
    // membership is excluded because that surface can persist attacker-chosen
    // peer origins and drive server-side fan-out traffic.
    let replication_mesh_routes = Router::new()
        .route(
            "/internal/replicate",
            post(internal::replicate_ops_with_headers),
        )
        .route("/internal/ops", get(internal::get_ops))
        .route("/internal/tenants", get(internal::list_tenants))
        .route(
            "/internal/snapshot/:tenantId",
            get(internal::internal_snapshot),
        )
        .route(
            "/internal/analytics-rollup",
            post(internal::receive_analytics_rollup),
        )
        .with_state(state.clone());

    let internal_routes = if auth_enabled {
        // Auth mode: expose all internal routes plus admin key rotation.
        let admin_internal_routes = Router::new()
            .route(
                "/internal/application-configuration/prepare",
                post(handlers::dictionary_configuration::prepare),
            )
            .route(
                "/internal/application-configuration",
                get(handlers::dictionary_configuration::current)
                    .put(handlers::dictionary_configuration::install),
            )
            .route("/internal/cluster/peers", post(internal::add_cluster_peer))
            .route(
                "/internal/build-info",
                get(handlers::health::protected_build_info),
            )
            .route(
                "/internal/indexes/:indexName/count",
                post(internal::count_only_search),
            )
            .route(
                "/internal/cluster/peers/:node_id",
                delete(internal::remove_cluster_peer),
            )
            .route("/internal/rollup-cache", get(internal::rollup_cache_status))
            .route("/internal/storage", get(internal::storage_all))
            .route("/internal/storage/:indexName", get(internal::storage_index))
            .route(
                "/internal/ha/status",
                get(crate::handlers::ha_control::status),
            )
            .route(
                "/internal/ha/promote",
                post(crate::handlers::ha_control::promote),
            )
            .route(
                "/internal/release-write-fence/status",
                get(internal::release_write_fence_status),
            )
            .route(
                "/internal/release-write-fence/acquire",
                post(internal::acquire_release_write_fence),
            )
            .route(
                "/internal/release-write-fence/release",
                post(internal::release_release_write_fence),
            )
            .route("/internal/pause/:indexName", post(internal::pause_index))
            .route("/internal/resume/:indexName", post(internal::resume_index))
            .route(
                "/internal/rotate-admin-key",
                post(internal::rotate_admin_key),
            )
            .with_state(state.clone());
        let admin_internal_routes = if state.manager.ha_log().is_some() {
            admin_internal_routes.merge(
                Router::new()
                    .route("/internal/ha/replace", post(handlers::ha_control::replace))
                    .route("/internal/ha/settle/:index", post(crate::ha_log::settle))
                    .route(
                        "/internal/ha/replace/start",
                        post(handlers::ha_control::replace_start),
                    )
                    .route(
                        "/internal/ha/replace/:id",
                        get(handlers::ha_control::replace_status),
                    )
                    .route(
                        "/internal/ha/indexes",
                        post(handlers::ha_control::register_index)
                            .get(handlers::ha_control::list_indexes)
                            .delete(handlers::ha_control::remove_index),
                    )
                    .with_state(state.clone()),
            )
        } else {
            admin_internal_routes
        };
        #[cfg(feature = "fault-injection")]
        let admin_internal_routes = admin_internal_routes.merge(build_fault_routes(state.clone()));
        let admin_routes = Router::new()
            .merge(internal_read_routes)
            .merge(replication_mesh_routes)
            .merge(admin_internal_routes);
        let admin_routes = if api_profile == ApiProfile::PaidBetaV5 {
            admin_routes.merge(
                Router::new()
                    .route(
                        "/internal/recommendations/analytics",
                        get(handlers::recommend::recommendation_analytics),
                    )
                    .with_state(state.clone()),
            )
        } else {
            admin_routes
        };
        if (api_profile == ApiProfile::PaidBetaV4 && PBV4_CRAWLER_ROUTES_ENABLED)
            || api_profile == ApiProfile::PaidBetaV5
        {
            admin_routes.merge(build_pbv4_crawler_routes(state.clone()))
        } else {
            admin_routes
        }
    } else {
        // No-auth mode still needs replication/catch-up routes for HA convergence.
        Router::new()
            .merge(internal_read_routes)
            .merge(replication_mesh_routes)
    };

    public_routes.merge(internal_routes)
}

/// Wave-0 freezes the canonical route wiring without exposing an incomplete
/// crawler runtime. The PBV4 coordinator alone may flip this after the full
/// publication/replay/cancellation proof lands.
pub(crate) const PBV4_CRAWLER_ROUTES_ENABLED: bool = false;

fn build_pbv4_crawler_routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/internal/crawler/runs",
            post(handlers::crawler::start_crawler_run),
        )
        .route(
            "/internal/crawler/runs/:run_id",
            get(handlers::crawler::get_crawler_run),
        )
        .route(
            "/internal/crawler/runs/:run_id/cancel",
            post(handlers::crawler::cancel_crawler_run),
        )
        .route(
            "/internal/crawler/runs/:run_id/ack",
            post(handlers::crawler::ack_crawler_run),
        )
        .with_state(state)
}

#[cfg(feature = "fault-injection")]
fn build_fault_routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/internal/fault/sleep", get(fault_sleep))
        .route("/internal/fault/panic", get(fault_panic))
        .with_state(state)
}

#[cfg(feature = "fault-injection")]
async fn fault_sleep() -> &'static str {
    tracing::info!(marker = FAULT_SLEEP_LOG_MARKER, "fault sleep route started");
    tokio::time::sleep(FAULT_SLEEP_DURATION).await;
    "ok"
}

#[cfg(feature = "fault-injection")]
async fn fault_panic() -> &'static str {
    panic!("fault injection panic route");
}

/// Builds analytics API routes for top searches, click-through, and conversion rates.
fn build_analytics_routes(state: Arc<AppState>, collector: Arc<AnalyticsCollector>) -> Router {
    let analytics_engine = state
        .analytics_engine
        .as_ref()
        .expect("Analytics engine should be initialized");

    let analytics_routes = Router::new()
        .route("/2/searches", get(analytics::get_top_searches))
        .route("/2/searches/count", get(analytics::get_search_count))
        .route("/2/searches/noResults", get(analytics::get_no_results))
        .route(
            "/2/searches/noResultRate",
            get(analytics::get_no_result_rate),
        )
        .route("/2/searches/noClicks", get(analytics::get_no_clicks))
        .route("/2/searches/noClickRate", get(analytics::get_no_click_rate))
        .route(
            "/2/clicks/clickThroughRate",
            get(analytics::get_click_through_rate),
        )
        .route(
            "/2/clicks/averageClickPosition",
            get(analytics::get_average_click_position),
        )
        .route("/2/clicks/positions", get(analytics::get_click_positions))
        .route(
            "/2/conversions/conversionRate",
            get(analytics::get_conversion_rate),
        )
        .route(
            "/2/conversions/addToCartRate",
            get(analytics::get_add_to_cart_rate),
        )
        .route(
            "/2/conversions/purchaseRate",
            get(analytics::get_purchase_rate),
        )
        .route("/2/conversions/revenue", get(analytics::get_revenue))
        .route("/2/hits", get(analytics::get_top_hits))
        .route("/2/filters", get(analytics::get_top_filters))
        .route(
            "/2/filters/noResults",
            get(analytics::get_filters_no_results),
        )
        .route("/2/filters/:attribute", get(analytics::get_filter_values))
        .route("/2/users/count", get(analytics::get_users_count))
        .route("/2/status", get(analytics::get_analytics_status))
        .route("/2/devices", get(analytics::get_device_breakdown))
        .route("/2/countries", get(analytics::get_countries))
        .route("/2/geo", get(analytics::get_geo_breakdown))
        .route("/2/geo/:country", get(analytics::get_geo_top_searches))
        .route("/2/geo/:country/regions", get(analytics::get_geo_regions))
        .route("/2/overview", get(analytics::get_overview))
        .route("/2/analytics/seed", post(analytics::seed_analytics))
        .route("/2/analytics/clear", delete(analytics::clear_analytics))
        .route("/2/analytics/flush", post(analytics::flush_analytics));

    let analytics_routes = analytics_routes
        .with_state(Arc::clone(analytics_engine))
        .layer(Extension(collector));

    let analytics_cleanup_routes = Router::new()
        .route("/2/analytics/cleanup", post(analytics::cleanup_analytics))
        .with_state(state);

    analytics_routes.merge(analytics_cleanup_routes)
}

/// Builds A/B testing experiment management routes.
fn build_experiments_routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/2/abtests",
            post(handlers::experiments::create_experiment)
                .get(handlers::experiments::list_experiments),
        )
        .route(
            "/2/abtests/estimate",
            post(handlers::experiments::estimate_ab_test),
        )
        .route(
            "/2/abtests/:id",
            get(handlers::experiments::get_experiment)
                .put(handlers::experiments::update_experiment)
                .delete(handlers::experiments::delete_experiment),
        )
        .route(
            "/2/abtests/:id/start",
            post(handlers::experiments::start_experiment),
        )
        .route(
            "/2/abtests/:id/stop",
            post(handlers::experiments::stop_experiment),
        )
        .route(
            "/2/abtests/:id/conclude",
            post(handlers::experiments::conclude_experiment),
        )
        .route(
            "/2/abtests/:id/results",
            get(handlers::experiments::get_experiment_results),
        )
        .with_state(state)
}

/// Builds click/conversion event ingestion and GDPR profile-deletion routes.
fn build_insights_routes(
    analytics_collector: Arc<AnalyticsCollector>,
    idempotency_cache: Arc<crate::idempotency::IdempotencyCache>,
    data_dir: &Path,
    notification_service: Option<Arc<crate::notifications::NotificationService>>,
    auth_enabled: bool,
) -> Router {
    let gdpr_delete_state = GdprDeleteState {
        analytics_collector: analytics_collector.clone(),
        profile_store_base_path: data_dir.to_path_buf(),
        gdpr_notifier: notification_service,
    };

    let internal = if auth_enabled {
        Router::new()
            .route(
                "/internal/user-token-deletion",
                post(handlers::internal_user_deletion::user_token_deletion),
            )
            .with_state(gdpr_delete_state.clone())
    } else {
        Router::new()
    };
    Router::new()
        .merge(internal)
        .route("/1/events", post(handlers::insights::post_events))
        .route("/1/events/debug", get(handlers::insights::get_debug_events))
        .layer(Extension(idempotency_cache))
        .with_state(analytics_collector)
        .merge(
            Router::new()
                .route(
                    "/1/indexes/:indexName/usertokens/:userToken",
                    delete(handlers::insights::delete_index_usertoken),
                )
                .route(
                    "/1/usertokens/:userToken",
                    delete(handlers::insights::delete_usertoken),
                )
                .with_state(gdpr_delete_state),
        )
}

fn build_cors_origin_layer(mode: &CorsMode) -> CorsLayer {
    let max_age = std::time::Duration::from_secs(86400);
    match mode {
        CorsMode::LoopbackOnly => CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(is_loopback_origin))
            .max_age(max_age),
        CorsMode::Restricted(origins) => CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins.iter().cloned()))
            .max_age(max_age),
    }
}

pub(crate) fn build_cors_layer(mode: &CorsMode) -> CorsLayer {
    build_cors_origin_layer(mode)
        .allow_methods(Any)
        .allow_headers(Any)
}

fn build_profile_cors_layer(mode: &CorsMode, profile: ApiProfile) -> CorsLayer {
    if !matches!(
        profile,
        ApiProfile::PaidBetaV3 | ApiProfile::PaidBetaV4 | ApiProfile::PaidBetaV5
    ) {
        return build_cors_layer(mode);
    }

    build_cors_origin_layer(mode)
        .allow_methods([Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            HeaderName::from_static("x-algolia-application-id"),
            HeaderName::from_static("x-algolia-api-key"),
            HeaderName::from_static("x-algolia-agent"),
        ])
}

async fn enforce_profile_cors_admission(
    request: Request<axum::body::Body>,
    next: middleware::Next,
    profile: ApiProfile,
) -> Response {
    if matches!(
        profile,
        ApiProfile::PaidBetaV3 | ApiProfile::PaidBetaV4 | ApiProfile::PaidBetaV5
    ) && request.method() == Method::OPTIONS
    {
        let requested_method = request
            .headers()
            .get("access-control-request-method")
            .and_then(|value| value.to_str().ok());
        let customer_path = match profile {
            ApiProfile::PaidBetaV3 => is_paid_beta_v3_customer_path(request.uri().path()),
            ApiProfile::PaidBetaV4 => is_paid_beta_v4_customer_path(request.uri().path()),
            ApiProfile::PaidBetaV5 => is_paid_beta_v5_customer_path(request.uri().path()),
            _ => false,
        };
        if !customer_path || requested_method != Some("POST") {
            return StatusCode::NOT_FOUND.into_response();
        }
    }
    next.run(request).await
}

/// TODO: Document is_loopback_origin.
fn is_loopback_origin(origin: &axum::http::HeaderValue, _: &axum::http::request::Parts) -> bool {
    let Ok(raw_origin) = origin.to_str() else {
        return false;
    };
    let Ok(uri) = raw_origin.parse::<axum::http::Uri>() else {
        return false;
    };
    let Some(scheme) = uri.scheme_str() else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let Some(host) = uri.host() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }

    let normalized_host = host.trim_start_matches('[').trim_end_matches(']');
    normalized_host
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Parse `FLAPJACK_MAX_BODY_MB`-style values.
///
/// Missing, empty, or invalid values use the default of 100 MB.
/// Zero is a valid parse result (matches `usize` semantics).
pub(crate) fn max_body_mb_from_value(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.parse().ok()).unwrap_or(100)
}

/// Parse `FLAPJACK_REQUEST_TIMEOUT_SECS`-style values.
///
/// Missing, empty, invalid, or non-positive values use 300s. That is above the
/// durable write acknowledgement default and keeps migration admission/uploads
/// bounded without cutting off normal long-running setup work.
pub(crate) fn request_timeout_secs_from_value(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS)
}

/// Parse `FLAPJACK_MAX_CONCURRENT_REQUESTS`-style values.
///
/// Missing, empty, invalid, or non-positive values use 1024 admitted in-flight
/// requests. The cap is global across routes; excess requests queue in
/// `poll_ready` rather than receiving a shed-load response.
pub(crate) fn max_concurrent_requests_from_value(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENT_REQUESTS)
}

fn content_security_policy_from_value(raw: Option<&str>) -> HeaderValue {
    let Some(policy) = raw.map(str::trim).filter(|policy| !policy.is_empty()) else {
        return HeaderValue::from_static(DEFAULT_CONTENT_SECURITY_POLICY);
    };

    HeaderValue::from_str(policy)
        .unwrap_or_else(|_| HeaderValue::from_static(DEFAULT_CONTENT_SECURITY_POLICY))
}

async fn insert_security_headers(
    request: Request<axum::body::Body>,
    next: middleware::Next,
    policy: SecurityHeaderPolicy,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    // Stage 1 recorded Swagger UI as same-origin external scripts only, so it
    // needs no route-specific CSP. `frame-ancestors` is the canonical frame
    // protection owner instead of a duplicate path helper or X-Frame-Options.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        policy.content_security_policy.clone(),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static(REFERRER_POLICY_VALUE),
    );
    headers.insert(
        PERMISSIONS_POLICY,
        HeaderValue::from_static(PERMISSIONS_POLICY_VALUE),
    );

    // Strict-Transport-Security is deliberately omitted while this server has
    // no HTTPS listener; advertising HSTS on an HTTP-only endpoint would be a
    // misleading transport guarantee.
    response
}

fn panic_json_response(_panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    crate::error_response::json_error(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error",
    )
}

/// TODO: Document app_id_layer.
pub(crate) fn app_id_layer(app: Router) -> Router {
    app.layer(middleware::from_fn(
        |mut request: axum::extract::Request, next: middleware::Next| async move {
            if request.extensions().get::<AuthenticatedAppId>().is_none() {
                // Dictionaries still need a tenant key in open mode, where auth is intentionally skipped.
                let application_id = request_application_id(&request).unwrap_or_else(|| {
                    flapjack::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID.to_string()
                });
                request
                    .extensions_mut()
                    .insert(AuthenticatedAppId(application_id));
            }
            next.run(request).await
        },
    ))
}

#[doc(hidden)]
pub fn apply_global_mutation_fence(
    app: Router,
    mutation_fence: crate::pause_registry::GlobalMutationFence,
) -> Router {
    app.layer(middleware::from_fn(move |request, next| {
        let mutation_fence = mutation_fence.clone();
        enforce_global_mutation_fence(request, next, mutation_fence)
    }))
}

/// TODO: Document apply_middleware.
fn apply_middleware(
    app: Router,
    state: Arc<AppState>,
    trusted_proxy_matcher: Arc<TrustedProxyMatcher>,
    authentication: Option<AuthenticationOwners>,
    config: &RouterConfig,
    resource_bounds: ResourceBounds,
) -> Router {
    let max_body_mb: usize =
        max_body_mb_from_value(std::env::var("FLAPJACK_MAX_BODY_MB").ok().as_deref());
    let ha_snapshot_timeout = state
        .manager
        .ha_log()
        .map(|log| log.config.snapshot_timeout);
    let security_header_policy = SecurityHeaderPolicy::from_env();
    let mutation_fence = state.global_mutation_fence.clone();

    let mgr_for_pressure = Arc::clone(&state.manager);
    let default_facet_cache_cap = state
        .manager
        .facet_cache_cap
        .load(std::sync::atomic::Ordering::Relaxed);

    let memory_middleware = middleware::from_fn(
        move |request: axum::extract::Request, next: middleware::Next| {
            let manager = mgr_for_pressure.clone();
            async move {
                crate::memory_middleware::memory_pressure_guard(
                    request,
                    next,
                    &manager,
                    default_facet_cache_cap,
                )
                .await
            }
        },
    );

    let app = app.layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        crate::retry_adoption::middleware,
    ));

    // Auth layer — only applied when authentication is enabled (KeyStore present).
    // In open mode (--no-auth), the layer is omitted entirely so requests never
    // enter authenticate_and_authorize and never depend on RateLimiter/TrustedProxyMatcher.
    let app = if let Some(AuthenticationOwners {
        key_store: ks,
        session_store,
    }) = authentication
    {
        let rate_limiter = RateLimiter::new();
        let trusted_proxies = trusted_proxy_matcher.clone();
        let disable_dashboard = config.disable_dashboard;
        let replication_peer_credential =
            ReplicationPeerCredential::from_optional_secret(config.replication_api_key.clone());
        let auth_layer = middleware::from_fn(
            move |mut request: axum::extract::Request, next: middleware::Next| {
                let ks = ks.clone();
                let rl = rate_limiter.clone();
                let tp = trusted_proxies.clone();
                let peer_credential = replication_peer_credential.clone();
                let session_store = session_store.clone();
                async move {
                    request.extensions_mut().insert(ks);
                    request.extensions_mut().insert(tp);
                    request.extensions_mut().insert(rl);
                    request.extensions_mut().insert(peer_credential);
                    request.extensions_mut().insert(session_store);
                    authenticate_and_authorize(request, next, disable_dashboard).await
                }
            },
        );
        app.layer(auth_layer)
    } else {
        app
    };

    let api_profile = config.api_profile;
    apply_global_mutation_fence(app_id_layer(app), mutation_fence)
        .layer(memory_middleware)
        .layer(DefaultBodyLimit::max(max_body_mb * 1024 * 1024))
        .layer(middleware::from_fn(normalize_content_type))
        // GlobalConcurrencyLimitLayer queues in poll_ready with one shared
        // semaphore across cloned routes. The request timeout starts inside the
        // call below, so it bounds admitted request execution, not queue wait.
        // This stage intentionally does not shed load.
        .layer(GlobalConcurrencyLimitLayer::new(
            resource_bounds.max_concurrent_requests,
        ))
        .layer(middleware::from_fn(
            move |request: Request<axum::body::Body>, next: middleware::Next| {
                let timeout = if request.method() == Method::POST
                    && ((request.uri().path().starts_with("/1/indexes/")
                        && request.uri().path().ends_with("/snapshot"))
                        || request.uri().path() == "/internal/ha/promote")
                {
                    // Export, checkpoint, blob and note each retain a bounded
                    // snapshot budget; the generic five-minute HTTP deadline must
                    // not truncate a valid long snapshot transfer.
                    ha_snapshot_timeout
                        .map(|timeout| timeout.saturating_mul(4))
                        .unwrap_or(resource_bounds.request_timeout)
                } else {
                    resource_bounds.request_timeout
                };
                enforce_request_timeout(request, next, timeout)
            },
        ))
        .layer(middleware::from_fn(ensure_json_errors))
        .layer(build_profile_cors_layer(&config.cors_mode, api_profile))
        // CORS short-circuits valid preflights, so this profile gate must wrap
        // it to keep every unpublished PBV3 route and method hidden.
        .layer(middleware::from_fn(move |request, next| {
            enforce_profile_cors_admission(request, next, api_profile)
        }))
        .layer(middleware::from_fn(allow_private_network))
        .layer(middleware::from_fn(observe_request_latency))
        // Catch panics inside request_id_middleware so the canonical 500 JSON
        // response still receives x-request-id.
        .layer(CatchPanicLayer::custom(panic_json_response))
        .layer(middleware::from_fn(request_id_middleware))
        .layer(middleware::from_fn(move |request, next| {
            insert_security_headers(request, next, security_header_policy.clone())
        }))
        .layer(Extension(api_profile))
}

async fn enforce_global_mutation_fence(
    mut request: axum::extract::Request,
    next: middleware::Next,
    mutation_fence: crate::pause_registry::GlobalMutationFence,
) -> Response {
    let policy = route_policy(request.method(), request.uri().path());
    let requires_permit = match policy.effect {
        RouteEffect::Mutation => true,
        RouteEffect::Read | RouteEffect::FenceControl => false,
        RouteEffect::Unmapped => !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        ),
    };
    if !requires_permit {
        return next.run(request).await;
    }

    let permit = match mutation_fence.admit_mutation().await {
        Ok(permit) => permit,
        Err(_) => {
            let mut response = crate::error_response::json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Mutations are temporarily unavailable during a release upgrade",
            );
            response.headers_mut().insert(
                "x-flapjack-write-ambiguous",
                axum::http::HeaderValue::from_static("false"),
            );
            return response;
        }
    };
    request.extensions_mut().insert(permit.clone());
    crate::pause_registry::scope_request_mutation(permit, next.run(request)).await
}

async fn enforce_request_timeout(
    request: Request<axum::body::Body>,
    next: middleware::Next,
    timeout: Duration,
) -> Response {
    // A measured 1M-record bulk-replace import takes 1,243 seconds and must keep
    // its upload body attached until durable spool EOF. Six times the configured
    // request timeout gives the default upload 1,800 seconds while retaining a
    // finite deadline against authenticated slow-upload resource exhaustion.
    let timeout =
        if request.method() == Method::POST && request.uri().path() == BULK_REPLACE_UPLOAD_PATH {
            timeout.saturating_mul(BULK_REPLACE_TIMEOUT_MULTIPLIER)
        } else {
            timeout
        };

    match tokio::time::timeout(timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

#[cfg(test)]
#[path = "router_inline_tests.rs"]
mod tests;
