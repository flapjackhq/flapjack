//! Stub summary for engine/flapjack-http/src/auth_tests/route_acl_tests/required_acl_tests.rs.
use super::super::*;
use crate::auth::route_acl::{route_policy, RouteAcl, RouteEffect};

// ── required_acl_for_route ──

fn assert_required_acl(method: Method, path: &str, acl: &'static str) {
    assert_eq!(
        required_acl_for_route(&method, path),
        RouteAcl::Required(acl)
    );
}

fn assert_public_route(method: Method, path: &str) {
    assert_eq!(required_acl_for_route(&method, path), RouteAcl::Public);
}

fn assert_unmapped_route(method: Method, path: &str) {
    assert_eq!(required_acl_for_route(&method, path), RouteAcl::Unmapped);
}

fn assert_peer_or_admin_route(method: Method, path: &str) {
    assert_eq!(required_acl_for_route(&method, path), RouteAcl::PeerOrAdmin);
}

fn assert_route_effect(method: Method, path: &str, effect: RouteEffect) {
    assert_eq!(
        route_policy(&method, path).effect,
        effect,
        "{method} {path}"
    );
}

#[test]
fn route_policy_distinguishes_safe_post_reads_from_mutations() {
    for (method, path) in [
        (Method::POST, "/1/indexes/products/query"),
        (Method::POST, "/1/indexes/products/browse"),
        (Method::POST, "/1/indexes/products/chat"),
        (Method::POST, "/1/indexes/products/objects"),
        (Method::POST, "/1/dictionaries/stopwords/search"),
        (Method::POST, "/1/migrations/algolia/preview"),
        (Method::POST, "/1/migrations/typesense/list-indexes"),
        (Method::POST, "/2/abtests/estimate"),
        (Method::POST, "/internal/indexes/products/count"),
    ] {
        assert_route_effect(method, path, RouteEffect::Read);
    }

    for (method, path) in [
        (Method::POST, "/1/indexes/products/batch"),
        (Method::PUT, "/1/indexes/products/settings"),
        (Method::POST, "/1/events"),
        (Method::POST, "/internal/replicate"),
        (Method::POST, "/1/migrations/algolia"),
        (Method::POST, "/1/configs/products/build"),
        (Method::POST, "/internal/crawler/runs"),
    ] {
        assert_route_effect(method, path, RouteEffect::Mutation);
    }
}

#[test]
fn post_metadata_reads_keep_their_existing_acl() {
    for (path, acl) in [
        ("/1/indexes/products/synonyms/search", "editSettings"),
        ("/1/indexes/products/rules/search", "editSettings"),
        ("/1/keys/generateSecuredApiKey", "admin"),
    ] {
        assert_required_acl(Method::POST, path, acl);
        assert_route_effect(Method::POST, path, RouteEffect::Read);
        for method in [Method::PUT, Method::DELETE] {
            assert_required_acl(method.clone(), path, acl);
            assert_route_effect(method, path, RouteEffect::Mutation);
        }
    }
}

#[test]
fn release_fence_controls_are_the_only_control_bypass() {
    for path in [
        "/internal/release-write-fence/status",
        "/internal/release-write-fence/acquire",
        "/internal/release-write-fence/release",
    ] {
        let method = if path.ends_with("status") {
            Method::GET
        } else {
            Method::POST
        };
        assert_route_effect(method.clone(), path, RouteEffect::FenceControl);
        assert_required_acl(method, path, "admin");
    }
    assert_route_effect(
        Method::POST,
        "/internal/release-write-fence/unknown",
        RouteEffect::Mutation,
    );
}

#[test]
fn unknown_unsafe_route_is_unmapped_and_therefore_fails_closed_when_fenced() {
    assert_route_effect(Method::POST, "/future/write-route", RouteEffect::Unmapped);
}

#[test]
fn mapped_route_returns_exact_required_acl() {
    assert_required_acl(Method::GET, "/1/indexes", "listIndexes");
}

#[test]
fn unknown_protected_path_is_unmapped() {
    assert_unmapped_route(Method::GET, "/1/definitely-not-a-real-route");
}

#[test]
fn head_indexes_collection_requires_list_indexes_acl() {
    assert_required_acl(Method::HEAD, "/1/indexes", "listIndexes");
}

#[test]
fn unregistered_put_index_method_is_unmapped() {
    assert_unmapped_route(Method::PUT, "/1/indexes/products");
}

#[test]
fn acl_keys_admin() {
    assert_required_acl(Method::GET, "/1/keys", "admin");
    assert_required_acl(Method::POST, "/1/keys", "admin");
}

/// Verify that all `/1/security/sources` sub-routes (GET, PUT, POST append, DELETE) require the `admin` ACL.
#[test]
fn acl_security_sources_requires_admin() {
    for method_and_path in [
        (Method::GET, "/1/security/sources"),
        (Method::PUT, "/1/security/sources"),
        (Method::POST, "/1/security/sources/append"),
        (Method::DELETE, "/1/security/sources/10.0.0.0%2F24"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "admin");
    }
}

#[test]
fn acl_analytics_endpoint() {
    assert_required_acl(Method::GET, "/2/searches", "analytics");
}

#[test]
fn acl_analytics_maintenance_routes_require_admin() {
    for method_and_path in [
        (Method::POST, "/2/analytics/seed"),
        (Method::DELETE, "/2/analytics/clear"),
        (Method::POST, "/2/analytics/cleanup"),
        (Method::POST, "/2/analytics/flush"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "admin");
    }
}

/// Verify that AB test endpoints enforce ACL restrictions: GET requests require `analytics` permission, POST/PUT/DELETE requests require `editSettings` permission.
#[test]
fn acl_abtests_reads_require_analytics_and_writes_require_edit_settings() {
    for method_and_path in [
        (Method::GET, "/2/abtests"),
        (Method::HEAD, "/2/abtests"),
        (Method::GET, "/2/abtests/123"),
        (Method::HEAD, "/2/abtests/123"),
        (Method::GET, "/2/abtests/123/results"),
        (Method::HEAD, "/2/abtests/123/results"),
        (Method::POST, "/2/abtests/estimate"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "analytics");
    }

    for method_and_path in [
        (Method::POST, "/2/abtests"),
        (Method::PUT, "/2/abtests/123"),
        (Method::DELETE, "/2/abtests/123"),
        (Method::POST, "/2/abtests/123/start"),
        (Method::POST, "/2/abtests/123/stop"),
        (Method::POST, "/2/abtests/123/conclude"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "editSettings");
    }
}

#[test]
fn event_ingestion_requires_search() {
    assert_required_acl(Method::POST, "/1/events", "search");
}

#[test]
fn event_debugger_requires_analytics() {
    assert_required_acl(Method::GET, "/1/events/debug", "analytics");
}

#[test]
fn acl_usertoken_delete_requires_delete_object() {
    assert_required_acl(Method::DELETE, "/1/usertokens/user_123", "deleteObject");
}

#[test]
fn exact_index_usertoken_delete_requires_admin() {
    assert_required_acl(
        Method::DELETE,
        "/1/indexes/products/usertokens/user_123",
        "admin",
    );
}

#[test]
fn acl_list_indexes() {
    assert_required_acl(Method::GET, "/1/indexes", "listIndexes");
}

#[test]
fn acl_get_single_index_route_requires_search() {
    assert_required_acl(Method::GET, "/1/indexes/products", "search");
}

#[test]
fn acl_head_single_index_route_requires_search() {
    assert_required_acl(Method::HEAD, "/1/indexes/products", "search");
}

#[test]
fn acl_search_query() {
    assert_required_acl(Method::POST, "/1/indexes/products/query", "search");
}

#[test]
fn acl_chat_requires_inference() {
    assert_required_acl(Method::POST, "/1/indexes/products/chat", "inference");
}

#[test]
fn acl_browse() {
    assert_required_acl(Method::POST, "/1/indexes/products/browse", "browse");
}

#[test]
fn acl_batch_add_object() {
    assert_required_acl(Method::POST, "/1/indexes/products/batch", "addObject");
}

#[test]
fn acl_settings_get() {
    assert_required_acl(Method::GET, "/1/indexes/products/settings", "settings");
}

#[test]
fn acl_settings_put() {
    assert_required_acl(Method::PUT, "/1/indexes/products/settings", "editSettings");
}

#[test]
fn acl_delete_index() {
    assert_required_acl(Method::DELETE, "/1/indexes/products", "deleteIndex");
}

#[test]
fn acl_clear_delete_object() {
    assert_required_acl(Method::POST, "/1/indexes/products/clear", "deleteObject");
}

#[test]
fn acl_tasks() {
    assert_required_acl(Method::GET, "/1/tasks/123", "search");
}

#[test]
fn acl_task_singular_route() {
    assert_required_acl(Method::GET, "/1/task/123", "search");
}

#[test]
fn acl_index_task_route_requires_search() {
    assert_required_acl(Method::GET, "/1/indexes/products/task/123", "search");
}

#[test]
fn acl_tasks_collection_route_requires_search() {
    assert_required_acl(Method::GET, "/1/tasks", "search");
}

#[test]
fn acl_dictionaries_batch_edit_settings() {
    assert_required_acl(
        Method::POST,
        "/1/dictionaries/stopwords/batch",
        "editSettings",
    );
}

#[test]
fn acl_dictionaries_search_settings() {
    assert_required_acl(Method::POST, "/1/dictionaries/stopwords/search", "settings");
}

#[test]
fn acl_dictionaries_settings_and_languages() {
    assert_required_acl(Method::GET, "/1/dictionaries/*/settings", "settings");
    assert_required_acl(Method::HEAD, "/1/dictionaries/*/settings", "settings");
    assert_required_acl(Method::PUT, "/1/dictionaries/*/settings", "editSettings");
    assert_required_acl(Method::GET, "/1/dictionaries/*/languages", "settings");
}

// ── /internal/* ACL ──

#[test]
fn acl_internal_replicate_requires_peer_or_admin() {
    assert_peer_or_admin_route(Method::POST, "/internal/replicate");
}

#[test]
fn acl_internal_ops_requires_peer_or_admin() {
    assert_peer_or_admin_route(Method::GET, "/internal/ops");
}

#[test]
fn acl_internal_cluster_remove_peer_requires_admin() {
    assert_required_acl(Method::DELETE, "/internal/cluster/peers/node-b", "admin");
}

#[test]
fn acl_internal_pause_requires_admin() {
    assert_required_acl(Method::POST, "/internal/pause/myindex", "admin");
}

#[test]
fn acl_internal_storage_requires_admin() {
    assert_required_acl(Method::GET, "/internal/storage", "admin");
}

#[test]
fn acl_internal_snapshot_capability_requires_peer_or_admin() {
    assert_peer_or_admin_route(Method::GET, "/internal/snapshots/capability");
}

#[test]
fn acl_internal_cluster_add_peer_requires_admin() {
    assert_required_acl(Method::POST, "/internal/cluster/peers", "admin");
}

#[test]
fn acl_metrics_requires_admin() {
    assert_required_acl(Method::GET, "/metrics", "admin");
}

#[test]
fn acl_usage_endpoint_requires_usage_acl() {
    assert_required_acl(Method::GET, "/1/usage/search_operations", "usage");
    assert_required_acl(Method::GET, "/1/usage/search_operations/my_index", "usage");
}

#[test]
fn acl_migration_proxy_endpoints_require_admin() {
    assert_required_acl(Method::POST, "/1/migrate-from-algolia", "admin");
    assert_required_acl(Method::POST, "/1/algolia-list-indexes", "admin");
}

#[test]
fn acl_async_migration_routes_require_admin_with_segment_safe_prefix() {
    for source_provider in crate::handlers::migration::AsyncMigrationSourceProvider::PUBLIC {
        let provider = source_provider.as_str().unwrap();
        let provider_path = format!("/1/migrations/{provider}");
        let job_path = format!("{provider_path}/01890f8e-8b28-78e8-b542-8cfdcb2d4f24");

        assert_required_acl(Method::POST, &provider_path, "admin");
        // The neutral source-discovery route inherits the `/1/migrations/` prefix
        // owner in `auth/route_acl.rs` (left untouched); this asserts that inherited
        // admin requirement rather than adding a new ACL rule.
        assert_required_acl(
            Method::POST,
            &format!("{provider_path}/list-indexes"),
            "admin",
        );
        assert_required_acl(Method::GET, &job_path, "admin");
        assert_required_acl(Method::POST, &format!("{job_path}/cancel"), "admin");
        assert_required_acl(Method::POST, &format!("{job_path}/acknowledge"), "admin");
        assert_required_acl(Method::POST, &format!("{job_path}/resume"), "admin");
    }
    assert_required_acl(Method::POST, "/1/migrations/bulk-replace", "admin");
    assert_unmapped_route(Method::POST, "/1/migrations-evil/algolia");
}

#[test]
fn privacy_scrub_auth_private_command_requires_private_migration_acl() {
    assert_required_acl(
        Method::POST,
        "/1/migrations/privacy-scrub",
        "privateMigration",
    );
    assert_unmapped_route(Method::POST, "/1/migrations-privacy-scrub");
}

#[test]
fn acl_internal_acme_challenge_requires_admin() {
    // Only root-mounted ACME challenge routes are public. `/internal/*` stays admin-only.
    assert_required_acl(
        Method::GET,
        "/internal/.well-known/acme-challenge/Gs7BzSSSj3b7bXBFQ1DLx0iKs",
        "admin",
    );
}

#[test]
fn acl_root_acme_challenge_is_public() {
    // Route mounted by server.rs is `/.well-known/acme-challenge/:token`.
    assert_public_route(
        Method::GET,
        "/.well-known/acme-challenge/Gs7BzSSSj3b7bXBFQ1DLx0iKs",
    );
}

#[test]
fn public_path_helper_includes_root_acme_route() {
    assert!(is_public_path(
        "/.well-known/acme-challenge/token-123",
        false
    ));
    assert!(is_public_path("/health", false));
    assert!(!is_public_path("/internal/replicate", false));
}

#[test]
fn readiness_health_route_is_public_while_metrics_remains_admin_only() {
    assert_unmapped_route(Method::GET, "/health/ready");
    assert!(is_public_path("/health/ready", false));
    assert_required_acl(Method::GET, "/metrics", "admin");
    assert!(!is_public_path("/metrics", false));
}

#[test]
fn acme_challenge_path_helper_matches_root_route_only() {
    assert!(is_acme_challenge_path(
        "/.well-known/acme-challenge/token-123"
    ));
    assert!(!is_acme_challenge_path(
        "/internal/.well-known/acme-challenge/token-123"
    ));
    assert!(!is_acme_challenge_path("/internal/replicate"));
}

#[test]
fn public_path_helper_excludes_internal_acme_route() {
    assert!(!is_public_path(
        "/internal/.well-known/acme-challenge/token-123",
        false
    ));
}

/// TODO: Document public_path_helper_only_exposes_dashboard_mount.
#[test]
fn public_path_helper_only_exposes_dashboard_mount() {
    for path in [
        "/dashboard",
        "/dashboard/",
        "/dashboard/index.html",
        "/swagger-ui",
        "/swagger-ui/",
        "/api-docs/openapi.json",
    ] {
        assert_eq!(
            route_exposure(path, false),
            RouteExposure::Public,
            "path: {path}"
        );
        assert!(is_public_path(path, false), "path: {path}");

        assert_eq!(
            route_exposure(path, true),
            RouteExposure::Disabled,
            "path: {path}"
        );
        assert!(!is_public_path(path, true), "path: {path}");
    }

    assert_eq!(
        route_exposure("/dashboard-admin", false),
        RouteExposure::Protected
    );
    assert_eq!(
        route_exposure("/dashboard-admin", true),
        RouteExposure::Protected
    );
    assert!(!is_public_path("/dashboard-admin", false));
    assert!(!is_public_path("/dashboard-admin", true));
}
/// TODO: Document acl_personalization_strategy_requires_personalization.
#[test]
fn acl_personalization_strategy_requires_personalization() {
    assert_required_acl(
        Method::GET,
        "/1/strategies/personalization",
        "personalization",
    );
    assert_required_acl(
        Method::POST,
        "/1/strategies/personalization",
        "personalization",
    );
    assert_required_acl(
        Method::DELETE,
        "/1/strategies/personalization",
        "personalization",
    );
}

#[test]
fn acl_personalization_profile_requires_personalization() {
    assert_required_acl(
        Method::GET,
        "/1/profiles/personalization/user123",
        "personalization",
    );
    assert_required_acl(Method::DELETE, "/1/profiles/user123", "personalization");
}

#[test]
fn acl_recommendations_requires_recommendation() {
    assert_required_acl(
        Method::POST,
        "/1/indexes/my_index/recommendations",
        "recommendation",
    );
}

#[test]
fn acl_partial_update_post_requires_add_object() {
    assert_required_acl(
        Method::POST,
        "/1/indexes/products/abc123/partial",
        "addObject",
    );
}

/// Verify that export, import, snapshot, restore, and snapshots routes all require the `admin` ACL.
#[test]
fn acl_snapshot_routes_require_admin() {
    for method_and_path in [
        (Method::GET, "/1/indexes/products/export"),
        (Method::POST, "/1/indexes/products/import"),
        (Method::POST, "/1/indexes/products/snapshot"),
        (Method::POST, "/1/indexes/products/restore"),
        (Method::GET, "/1/indexes/products/snapshots"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "admin");
    }
}

#[test]
fn acl_compact_requires_admin() {
    assert_required_acl(Method::POST, "/1/indexes/products/compact", "admin");
}

/// Verify that recommend-rules sub-routes map batch to `editSettings`, search to `settings`, GET to `settings`, and DELETE to `editSettings`.
#[test]
fn acl_recommend_rules_routes_require_settings_acls() {
    assert_required_acl(
        Method::POST,
        "/1/indexes/products/related-products/recommend/rules/batch",
        "editSettings",
    );
    assert_required_acl(
        Method::POST,
        "/1/indexes/products/related-products/recommend/rules/search",
        "settings",
    );
    assert_required_acl(
        Method::GET,
        "/1/indexes/products/related-products/recommend/rules/rule_1",
        "settings",
    );
    assert_required_acl(
        Method::DELETE,
        "/1/indexes/products/related-products/recommend/rules/rule_1",
        "editSettings",
    );
}

#[test]
fn acl_logs_requires_logs() {
    assert_required_acl(Method::GET, "/1/logs/my_index", "logs");
}

#[test]
fn acl_query_suggestions_config_get_requires_settings() {
    assert_required_acl(Method::GET, "/1/configs", "settings");
    assert_required_acl(Method::GET, "/1/configs/products", "settings");
    assert_required_acl(Method::GET, "/1/configs/products/status", "settings");
}

/// Verify that mutating Query Suggestions config routes (POST, PUT, DELETE) require the `editSettings` ACL.
#[test]
fn acl_query_suggestions_config_write_requires_edit_settings() {
    for method_and_path in [
        (Method::POST, "/1/configs"),
        (Method::PUT, "/1/configs/products"),
        (Method::DELETE, "/1/configs/products"),
        (Method::POST, "/1/configs/products/build"),
    ] {
        assert_required_acl(method_and_path.0, method_and_path.1, "editSettings");
    }
}
