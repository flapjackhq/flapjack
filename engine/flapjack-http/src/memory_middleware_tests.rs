use super::*;
use axum::extract::MatchedPath;
use axum::http::Method;
use axum::middleware;
use flapjack::MemoryObserver;
use tempfile::TempDir;

// Examples from the production router, including the three migration providers.
const READ_POSTS: &[&str] = &[
    "/1/indexes/products/query",
    "/1/indexes/products/queries",
    "/1/indexes/*/queries",
    "/1/indexes/products/browse",
    "/1/indexes/products/facets/brand/query",
    "/1/indexes/products/facets/brand/searchForFacetValues",
    "/1/indexes/products/objects",
    "/1/indexes/*/objects",
    "/1/indexes/products/synonyms/search",
    "/1/indexes/products/rules/search",
    "/1/indexes/products/related-products/recommend/rules/search",
    "/1/indexes/*/recommendations",
    "/1/indexes/products/recommendations",
    "/1/dictionaries/stopwords/search",
    "/1/algolia-list-indexes",
    "/1/keys/generateSecuredApiKey",
    "/2/abtests/estimate",
    "/1/migrations/algolia/preview",
    "/1/migrations/algolia/list-indexes",
    "/1/migrations/typesense/preview",
    "/1/migrations/typesense/list-indexes",
    "/1/migrations/meilisearch/preview",
    "/1/migrations/meilisearch/list-indexes",
];

const WRITES: &[(&str, &str)] = &[
    ("POST", "/1/indexes/products/chat"),
    ("POST", "/1/indexes"),
    ("POST", "/1/indexes/products"),
    ("POST", "/1/indexes/products/batch"),
    ("POST", "/1/indexes/products/one/partial"),
    ("PUT", "/1/indexes/products/one"),
    ("DELETE", "/1/indexes/products/one"),
    ("DELETE", "/1/indexes/products"),
    ("POST", "/1/indexes/products/settings"),
    ("PUT", "/1/indexes/products/settings"),
    ("POST", "/1/indexes/products/operation"),
    ("POST", "/1/indexes/products/clear"),
    ("POST", "/1/indexes/products/compact"),
    ("POST", "/1/indexes/products/deleteByQuery"),
    ("POST", "/1/indexes/products/synonyms/batch"),
    ("POST", "/1/indexes/products/synonyms/clear"),
    ("POST", "/1/indexes/products/rules/batch"),
    ("POST", "/1/indexes/products/rules/clear"),
    ("PUT", "/1/indexes/products/synonyms/search"),
    ("DELETE", "/1/indexes/products/synonyms/search"),
    ("PUT", "/1/indexes/products/rules/search"),
    ("DELETE", "/1/indexes/products/rules/search"),
    (
        "POST",
        "/1/indexes/products/related-products/recommend/rules/batch",
    ),
    ("POST", "/1/indexes/products/import"),
    ("POST", "/1/indexes/products/snapshot"),
    ("POST", "/1/indexes/products/restore"),
    ("POST", "/1/keys"),
    ("POST", "/1/keys/example/restore"),
    ("PUT", "/1/keys/generateSecuredApiKey"),
    ("DELETE", "/1/keys/generateSecuredApiKey"),
    ("POST", "/1/dictionaries/stopwords/batch"),
    ("POST", "/1/dashboard/session"),
    ("POST", "/1/security/sources/append"),
    ("POST", "/1/configs"),
    ("POST", "/1/configs/products/build"),
    ("POST", "/1/events"),
    ("POST", "/1/strategies/personalization"),
    ("POST", "/2/abtests"),
    ("POST", "/2/abtests/1/start"),
    ("POST", "/2/abtests/1/stop"),
    ("POST", "/2/abtests/1/conclude"),
    ("POST", "/2/analytics/seed"),
    ("POST", "/2/analytics/flush"),
    ("POST", "/2/analytics/cleanup"),
    ("POST", "/1/migrate-from-algolia"),
    ("POST", "/1/migrations/algolia"),
    ("POST", "/1/migrations/algolia/job/cancel"),
    ("POST", "/1/migrations/algolia/job/resume"),
    ("POST", "/1/migrations/algolia/job/acknowledge"),
    ("POST", "/1/migrations/bulk-replace"),
    ("POST", "/1/migrations/bulk-replace/job/cancel"),
    ("POST", "/1/migrations/privacy-scrub"),
];

struct RestorePressure(Option<PressureLevel>);
impl Drop for RestorePressure {
    fn drop(&mut self) {
        MemoryObserver::global().set_pressure_override(self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn memory_pressure_read_posts_follow_get_admission_over_http() {
    let observer = MemoryObserver::global();
    let _restore = RestorePressure(observer.pressure_override());
    let tmp = TempDir::new().unwrap();
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "pressure-test-only-admin-key",
    ));
    let manager = IndexManager::new(tmp.path().join("pressure"));
    let cache_cap = 1234;
    let pressure_manager = Arc::clone(&manager);
    // Keep the production router and its path matching. Replace handler work
    // after routing, so remote/model reads need no credentials or services.
    // An unregistered path still reaches the real fallback, never the probe.
    let app = crate::test_helpers::build_test_router(&tmp, Some(keys))
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                if request.extensions().get::<MatchedPath>().is_some() {
                    let mut response = StatusCode::OK.into_response();
                    response
                        .headers_mut()
                        .insert("x-pressure-route-probe", "1".parse().unwrap());
                    response
                } else {
                    next.run(request).await
                }
            },
        ))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let manager = Arc::clone(&pressure_manager);
            async move { memory_pressure_guard(request, next, &manager, cache_cap).await }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    let mut failures = Vec::new();
    for level in [
        PressureLevel::Normal,
        PressureLevel::Elevated,
        PressureLevel::Critical,
    ] {
        observer.set_pressure_override(Some(level));
        let requests = READ_POSTS
            .iter()
            .map(|path| ("POST", *path, true))
            .chain(WRITES.iter().map(|(method, path)| (*method, *path, false)))
            .chain([("GET", "/1/indexes/products/query", true)]);
        for (method, path, read) in requests {
            let expected =
                if level == PressureLevel::Critical || level == PressureLevel::Elevated && !read {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::OK
                };
            let response = client
                .request(
                    Method::from_bytes(method.as_bytes()).unwrap(),
                    format!("{base}{path}"),
                )
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            if response.status() != expected {
                failures.push(format!(
                    "{level} {method} {path}: {} != {expected}",
                    response.status()
                ));
            }
            if expected == StatusCode::OK {
                assert_eq!(
                    response
                        .headers()
                        .get("x-pressure-route-probe")
                        .and_then(|value| value.to_str().ok()),
                    Some("1"),
                    "registered route {method} {path}"
                );
            }
            if expected == StatusCode::SERVICE_UNAVAILABLE {
                assert_eq!(response.headers()["retry-after"], "5");
                let body: serde_json::Value = response.json().await.unwrap();
                assert_eq!(body["error"], "memory_pressure");
                assert_eq!(body["level"], level.to_string());
            }
        }
        assert_eq!(
            manager.facet_cache_cap.load(Ordering::Relaxed),
            match level {
                PressureLevel::Normal => cache_cap,
                PressureLevel::Elevated => cache_cap / 2,
                PressureLevel::Critical => 0,
            }
        );
        // Preserve both the internal/health exceptions and Critical behavior.
        for path in ["/health", "/internal/status", "/internal/pause/products"] {
            let method = if path.starts_with("/internal/pause/") {
                Method::POST
            } else {
                Method::GET
            };
            let expected = if level == PressureLevel::Critical && method == Method::POST {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            };
            assert_eq!(
                client
                    .request(method, format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
    }
    observer.set_pressure_override(Some(PressureLevel::Elevated));
    assert_eq!(
        client
            .post(format!("{base}/future/write-route"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(client);
    let _ = stop.send(());
    server.await.unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn memory_pressure_read_posts_real_search_handlers() {
    let observer = MemoryObserver::global();
    let _restore = RestorePressure(observer.pressure_override());
    observer.set_pressure_override(Some(PressureLevel::Normal));
    let tmp = TempDir::new().unwrap();
    let app = crate::test_helpers::build_test_router(&tmp, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    for (path, body) in [
        (
            "/1/indexes/products",
            serde_json::json!({"objectID":"one","title":"alpha","brand":"Apple"}),
        ),
        (
            "/1/indexes/products/settings",
            serde_json::json!({"attributesForFaceting":["searchable(brand)"]}),
        ),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let task: serde_json::Value = response.json().await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let response = client
                .get(format!("{base}/1/indexes/products/task/{}", task["taskID"]))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let state: serde_json::Value = response.json().await.unwrap();
            if state["status"] == "published" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fixture task must publish before its reads"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    observer.set_pressure_override(Some(PressureLevel::Elevated));
    for (path, body) in [
        (
            "/1/indexes/products/query",
            serde_json::json!({"query":"alpha"}),
        ),
        (
            "/1/indexes/products/queries",
            serde_json::json!({"requests":[{"indexName":"products","params":"query=alpha"}]}),
        ),
        (
            "/1/indexes/*/queries",
            serde_json::json!({"requests":[{"indexName":"products","params":"query=alpha"}]}),
        ),
        ("/1/indexes/products/browse", serde_json::json!({})),
        (
            "/1/indexes/products/facets/brand/query",
            serde_json::json!({"facetQuery":"A"}),
        ),
        (
            "/1/indexes/products/facets/brand/searchForFacetValues",
            serde_json::json!({"facetQuery":"A"}),
        ),
        (
            "/1/indexes/products/objects",
            serde_json::json!({"requests":[{"indexName":"products","objectID":"one"}]}),
        ),
        (
            "/1/indexes/*/objects",
            serde_json::json!({"requests":[{"indexName":"products","objectID":"one"}]}),
        ),
        (
            "/1/indexes/products/synonyms/search",
            serde_json::json!({"query":""}),
        ),
        (
            "/1/indexes/products/rules/search",
            serde_json::json!({"query":""}),
        ),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "real Elevated POST {path}"
        );
    }
    // Chat stores conversation exchanges even though its ACL policy is Read.
    let response = client
        .post(format!("{base}/1/indexes/products/chat"))
        .json(&serde_json::json!({"message":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "5");
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"], "memory_pressure");
    let response = client
        .get(format!("{base}/1/indexes/products/query?query=alpha"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let search: serde_json::Value = response.json().await.unwrap();
    assert_eq!(search["hits"][0]["objectID"], "one");
    let response = client
        .post(format!("{base}/1/indexes/products"))
        .json(&serde_json::json!({"objectID":"refused","title":"must not be admitted"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "5");
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(body.get("taskID").is_none());
    observer.set_pressure_override(Some(PressureLevel::Critical));
    for method in [Method::GET, Method::POST] {
        assert_eq!(
            client
                .request(method, format!("{base}/1/indexes/products/query"))
                .json(&serde_json::json!({"query":"alpha"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    observer.set_pressure_override(Some(PressureLevel::Normal));
    assert_eq!(
        client
            .get(format!("{base}/1/indexes/products/refused"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let record: serde_json::Value = client
        .get(format!("{base}/1/indexes/products/one"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(record["title"], "alpha");
    drop(client);
    let _ = stop.send(());
    server.await.unwrap();
}
