use super::*;
use base64::Engine as _;

const HIDE: &str = "x-flapjack-hide-unretrievable";
const FORCE: &str = "x-flapjack-forced-filters";
const APPLIED: &str = "x-flapjack-restrictions-applied";

fn fixture(tmp: &TempDir) -> Arc<AppState> {
    let state = crate::test_helpers::TestStateBuilder::new(tmp)
        .with_experiments()
        .with_analytics()
        .build_shared();
    state.manager.create_tenant("keys").unwrap();
    save_index_settings(
        &state,
        "keys",
        &flapjack::index::settings::IndexSettings {
            searchable_attributes: Some(vec![
                "title".into(),
                "secret".into(),
                "profile.email".into(),
            ]),
            attributes_for_faceting: vec![
                "filterOnly(tenant)".into(),
                "filterOnly(region)".into(),
                "searchable(brand)".into(),
            ],
            unretrievable_attributes: Some(vec![
                "secret".into(),
                "tenant".into(),
                "brand".into(),
                "profile.email".into(),
                "children.email".into(),
            ]),
            attributes_to_highlight: Some(vec!["secret".into(), "profile.email".into()]),
            attributes_to_snippet: Some(vec!["secret:5".into(), "profile.email:5".into()]),
            ..Default::default()
        },
    );
    state
}

async fn seed(state: &Arc<AppState>) {
    let docs = [
        ("a", "red", "us", "Apple"),
        ("b", "blue", "us", "Pear"),
        ("c", "red", "eu", "Apple"),
    ]
    .into_iter()
    .map(|(id, tenant, region, brand)| {
        let mut doc = Document::from_json(&json!({
            "objectID":id, "title":"trail", "secret":"hidden trail",
            "profile":{"email":"private trail", "name":"public trail"},
            "profile.email":"literal private trail",
            "children":[{"email":"child private trail", "label":"public child"}]
        }))
        .unwrap();
        for (name, value) in [("tenant", tenant), ("region", region), ("brand", brand)] {
            doc.fields
                .insert(name.into(), FieldValue::Facet(value.into()));
        }
        doc
    })
    .collect();
    state
        .manager
        .add_documents_sync("keys", docs)
        .await
        .unwrap();
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route("/1/indexes/:indexName", get(search_get))
        .route("/1/indexes/:indexName/queries", post(batch_search))
        .route(
            "/1/indexes/:indexName/browse",
            post(crate::handlers::browse::browse_index),
        )
        .route(
            "/1/indexes/:indexName/objects",
            post(crate::handlers::objects::get_objects),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(crate::handlers::facets::search_facet_values),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/searchForFacetValues",
            post(crate::handlers::facets::search_facet_values),
        )
        .route(
            "/1/indexes/:indexName/:objectID",
            get(crate::handlers::objects::get_object),
        )
        .with_state(state)
}

async fn call(
    app: &Router,
    path: &str,
    body: Option<Value>,
    headers: &[(&str, String)],
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(if body.is_some() {
            Method::POST
        } else {
            Method::GET
        })
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let mut request = builder
        .body(
            body.map(|v| Body::from(v.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    request.extensions_mut().insert(crate::auth::ApiKey {
        hash: "fixture".into(),
        salt: "fixture".into(),
        hmac_key: None,
        created_at: 0,
        acl: vec!["search".into(), "seeUnretrievableAttributes".into()],
        description: String::new(),
        indexes: Vec::new(),
        max_hits_per_query: 0,
        max_queries_per_ip_per_hour: 0,
        query_parameters: String::new(),
        referers: Vec::new(),
        restrict_sources: None,
        validity: 0,
    });
    app.clone().oneshot(request).await.unwrap()
}

fn forced(filters: &[&str]) -> String {
    base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(filters).unwrap())
}

fn ack(response: &axum::response::Response, expected: &str) {
    ack_headers(response.headers(), expected);
}

fn ack_headers(headers: &axum::http::HeaderMap, expected: &str) {
    let values: Vec<_> = headers.get_all(APPLIED).iter().collect();
    assert_eq!(values.len(), 1, "one acknowledgement header required");
    assert_eq!(values[0].to_str().unwrap(), expected);
}

fn records(body: &Value) -> Vec<&Value> {
    if let Some(hits) = body.get("hits").and_then(Value::as_array) {
        return hits.iter().collect();
    }
    if let Some(results) = body.get("results").and_then(Value::as_array) {
        return results.iter().flat_map(records).collect();
    }
    if body.get("objectID").is_some() {
        vec![body]
    } else {
        Vec::new()
    }
}

fn ids(body: &Value) -> Vec<&str> {
    let mut ids: Vec<_> = records(body)
        .into_iter()
        .map(|v| v["objectID"].as_str().unwrap())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn key_header_hide_covers_all_record_routes_and_nested_fields() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    for (path, body) in [
        (
            "/1/indexes/keys/query",
            Some(json!({"query":"trail","filters":"tenant:red"})),
        ),
        ("/1/indexes/keys?query=trail&filters=tenant%3Ared", None),
        (
            "/1/indexes/*/queries",
            Some(json!({"requests":[{"indexName":"keys","query":"trail","filters":"tenant:red"}]})),
        ),
        (
            "/1/indexes/keys/browse",
            Some(json!({"query":"trail","filters":"tenant:red"})),
        ),
        ("/1/indexes/keys/a", None),
        (
            "/1/indexes/*/objects",
            Some(
                json!({"requests":[{"indexName":"keys","objectID":"a"},{"indexName":"keys","objectID":"b"}]}),
            ),
        ),
    ] {
        let control = call(&app, path, body.clone(), &[]).await;
        assert_eq!(control.status(), StatusCode::OK, "{path}");
        let control = body_json(control).await;
        let count = records(&control).len();
        assert!(count > 0, "{path}: {control}");
        assert!(
            records(&control)
                .iter()
                .all(|hit| hit["secret"] == "hidden trail"),
            "privileged control: {path}"
        );
        if path.contains("query") || path.contains("queries") || path.contains("?query") {
            for hit in records(&control) {
                for metadata in ["_highlightResult", "_snippetResult"] {
                    assert!(
                        hit[metadata]["secret"]["value"].as_str().is_some(),
                        "positive metadata control: {path}: {hit}"
                    );
                }
            }
        }
        let response = call(&app, path, body, &[(HIDE, "true".into())]).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let applied = response.headers().clone();
        let body = body_json(response).await;
        assert_eq!(
            records(&body).len(),
            count,
            "filtering on hidden tenant must keep working"
        );
        for hit in records(&body) {
            for name in ["secret", "tenant", "brand", "profile.email"] {
                assert!(hit.get(name).is_none(), "{path}: {hit}");
            }
            assert!(hit["profile"].get("email").is_none(), "{path}: {hit}");
            assert_eq!(hit["profile"]["name"], "public trail");
            assert!(hit["children"][0].get("email").is_none(), "{path}: {hit}");
            assert_eq!(hit["children"][0]["label"], "public child");
            for metadata in ["_highlightResult", "_snippetResult"] {
                for name in ["secret", "profile.email"] {
                    assert!(hit[metadata].get(name).is_none(), "{path}: {hit}");
                }
            }
        }
        ack_headers(&applied, "hide-unretrievable");
    }
}

#[tokio::test]
async fn key_header_forced_trees_cannot_be_escaped_or_echoed() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    for filters in [
        "brand:Apple OR brand:Pear",
        "brand:\"Apple\" OR brand:\"Pear\"",
        "(brand:Apple OR brand:Pear) AND NOT region:xx",
        "NOT brand:Pear",
    ] {
        for (constraints, expected) in [
            (vec!["tenant:red"], vec!["a", "c"]),
            (vec!["tenant:red", "region:us"], vec!["a"]),
        ] {
            for (path, body) in [
                (
                    "/1/indexes/keys/query",
                    json!({"query":"trail","filters":filters}),
                ),
                (
                    "/1/indexes/*/queries",
                    json!({"requests":[{"indexName":"keys","params":format!("query=trail&filters={}",urlencoding::encode(filters))}]}),
                ),
            ] {
                let response = call(&app, path, Some(body), &[(FORCE, forced(&constraints))]).await;
                assert_eq!(response.status(), StatusCode::OK);
                let applied = response.headers().clone();
                let body = body_json(response).await;
                assert_eq!(ids(&body), expected, "{filters}: {body}");
                ack_headers(&applied, "forced-filters");
                let echo = body
                    .get("params")
                    .unwrap_or(&body["results"][0]["params"])
                    .as_str()
                    .unwrap();
                assert!(
                    !echo.contains("tenant") && !echo.contains("region%3Aus"),
                    "{echo}"
                );
            }
        }
    }
    for filters in ["tenant:blue) OR (objectID:b", "(tenant:red"] {
        let response = call(
            &app,
            "/1/indexes/keys/query",
            Some(json!({"filters":filters})),
            &[(FORCE, forced(&["tenant:red"]))],
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn key_header_forced_facets_and_cache_use_the_effective_filter() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let cache_state = Arc::clone(&state);
    let app = router(state);
    let control = body_json(
        call(
            &app,
            "/1/indexes/keys/query",
            Some(json!({"facets":["brand"]})),
            &[],
        )
        .await,
    )
    .await;
    assert_eq!(control["nbHits"], 3);
    assert_eq!(control["facets"]["brand"]["Apple"], 2);
    let response = call(
        &app,
        "/1/indexes/keys/query",
        Some(json!({"facets":["brand"]})),
        &[
            (FORCE, forced(&["tenant:red", "region:us"])),
            (HIDE, "true".into()),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let applied = response.headers().clone();
    let body = body_json(response).await;
    assert_eq!(body["nbHits"], 1);
    ack_headers(&applied, "hide-unretrievable,forced-filters");
    assert_eq!(ids(&body), vec!["a"]);
    assert_eq!(body["facets"]["brand"], json!({"Apple":1}));
    let facet_app = router(Arc::clone(&cache_state));
    let operand = json!({"requests":[{"indexName":"keys","type":"facet","facet":"brand"}]});
    let before = cache_state.manager.facet_cache.len();
    let cached_control = body_json(
        call(
            &facet_app,
            "/1/indexes/*/queries",
            Some(operand.clone()),
            &[],
        )
        .await,
    )
    .await;
    assert_eq!(cached_control["results"][0]["facetHits"][0]["count"], 2);
    assert!(
        cache_state.manager.facet_cache.len() > before,
        "eligible inline route populated cache"
    );
    // A different cached count proves this route reads the cache, rather than
    // producing the same answer by scanning the records again.
    let entries: Vec<_> = cache_state
        .manager
        .facet_cache
        .iter()
        .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
        .collect();
    for (key, mut entry) in entries {
        let cached = Arc::make_mut(&mut entry);
        cached.0 = std::time::Instant::now();
        for count in cached.2.values_mut().flatten() {
            count.count = 73;
        }
        cache_state.manager.facet_cache.insert(key, entry);
    }
    let cached_again = body_json(
        call(
            &facet_app,
            "/1/indexes/*/queries",
            Some(operand.clone()),
            &[],
        )
        .await,
    )
    .await;
    assert_eq!(
        cached_again["results"][0]["facetHits"][0]["count"], 73,
        "must read the cached count"
    );
    let restricted = body_json(
        call(
            &facet_app,
            "/1/indexes/*/queries",
            Some(operand),
            &[(FORCE, forced(&["tenant:red", "region:us"]))],
        )
        .await,
    )
    .await;
    assert_eq!(
        restricted["results"][0]["facetHits"],
        json!([{"value":"Apple","highlighted":"Apple","count":1}])
    );
    for path in [
        "/1/indexes/keys/facets/brand/query",
        "/1/indexes/keys/facets/brand/searchForFacetValues",
    ] {
        let response = call(
            &app,
            path,
            Some(json!({})),
            &[(FORCE, forced(&["tenant:red"])), (HIDE, "true".into())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        ack(&response, "forced-filters");
        let body = body_json(response).await;
        assert_eq!(
            body["facetHits"],
            json!([{"value":"Apple","highlighted":"Apple","count":2}])
        );
    }
    let response = call(
        &app,
        "/1/indexes/*/queries",
        Some(json!({"requests":[{"indexName":"keys","type":"facet","facet":"brand"}]})),
        &[(FORCE, forced(&["tenant:red", "region:us"]))],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "forced-filters");
    let body = body_json(response).await;
    assert_eq!(
        body["results"][0]["facetHits"],
        json!([{"value":"Apple","highlighted":"Apple","count":1}])
    );
    for filter in [
        "brand:Apple OR brand:Pear",
        "brand:\"Apple\" OR brand:\"Pear\"",
        "(brand:Apple OR brand:Pear) AND NOT region:xx",
        "NOT brand:Pear",
        "tenant:blue) OR (objectID:b",
        "(tenant:red",
    ] {
        for constraints in [vec!["tenant:red"], vec!["tenant:red", "region:us"]] {
            for path in [
                "/1/indexes/keys/facets/brand/query",
                "/1/indexes/keys/facets/brand/searchForFacetValues",
                "/1/indexes/*/queries",
            ] {
                let facet = json!({"filters":filter,"facetQuery":""});
                let body = if path.ends_with("/queries") {
                    json!({"requests":[{"indexName":"keys","type":"facet","facet":"brand","filters":filter}]})
                } else {
                    facet
                };
                let response = call(&app, path, Some(body), &[(FORCE, forced(&constraints))]).await;
                if filter.ends_with("(objectID:b") || filter == "(tenant:red" {
                    assert_eq!(
                        response.status(),
                        StatusCode::BAD_REQUEST,
                        "{path} {filter}"
                    );
                } else {
                    assert_eq!(response.status(), StatusCode::OK, "{path} {filter}");
                    ack(&response, "forced-filters");
                    let body = body_json(response).await;
                    let hits = body
                        .get("facetHits")
                        .unwrap_or(&body["results"][0]["facetHits"]);
                    assert_eq!(
                        *hits,
                        json!([{"value":"Apple","highlighted":"Apple","count":if constraints.len()==1 {2} else {1}}])
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn key_header_rejects_malformed_or_repeated_headers_before_dispatch() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(Arc::clone(&state));
    for headers in [
        vec![(HIDE, "false".into())],
        vec![(HIDE, "TRUE".into())],
        vec![(HIDE, "true".into()), (HIDE, "true".into())],
        vec![(FORCE, "%%%".into())],
        vec![(FORCE, forced(&[]))],
        vec![(
            FORCE,
            base64::engine::general_purpose::STANDARD.encode("{}"),
        )],
        vec![(
            FORCE,
            base64::engine::general_purpose::STANDARD.encode("[1]"),
        )],
        vec![(FORCE, forced(&["(tenant:red"]))],
        vec![
            (FORCE, forced(&["tenant:red"])),
            (FORCE, forced(&["tenant:red"])),
        ],
    ] {
        for (path, body) in [
            ("/1/indexes/keys/query", json!({})),
            (
                "/1/indexes/*/queries",
                json!({"requests":[{"indexName":"keys"}]}),
            ),
            ("/1/indexes/keys/browse", json!({})),
            ("/1/indexes/*/objects", json!({"requests":[]})),
            ("/1/indexes/keys/facets/brand/query", json!({})),
        ] {
            let response = call(&app, path, Some(body), &headers).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{path} {headers:?}"
            );
        }
        assert_eq!(
            call(&app, "/1/indexes/keys/a", None, &headers)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(state
        .usage_counters
        .iter()
        .all(|v| v.search_count.load(std::sync::atomic::Ordering::Relaxed) == 0));
}

#[tokio::test]
async fn key_header_acknowledges_empty_skipped_and_facet_operands_only_where_supported() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    let headers = [(FORCE, forced(&["tenant:red"])), (HIDE, "true".into())];
    for body in [
        json!({"requests":[]}),
        json!({"requests":[{"indexName":"keys","query":"no-such-word"}]}),
        json!({"requests":[{"indexName":"keys","type":"facet","facet":"brand"}]}),
        json!({"strategy":"stopIfEnoughMatches","requests":[{"indexName":"keys","hitsPerPage":1},{"indexName":"keys"}]}),
    ] {
        let response = call(&app, "/1/indexes/*/queries", Some(body), &headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        ack(&response, "hide-unretrievable,forced-filters");
    }
    let response = call(&app, "/1/indexes/keys/browse", Some(json!({})), &headers).await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable");
}

#[tokio::test]
async fn key_header_forced_filter_guards_promotions_even_when_filter_promotes_is_unset() {
    for filter_promotes in [None, Some(false), Some(true)] {
        let tmp = TempDir::new().unwrap();
        let state = fixture(&tmp);
        seed(&state).await;
        let mut consequence =
            json!({"promote":[{"objectID":"b","position":0},{"objectID":"a","position":1}]});
        if let Some(value) = filter_promotes {
            consequence["filterPromotes"] = json!(value);
        }
        let mut rules = flapjack::index::rules::RuleStore::new();
        rules.insert(serde_json::from_value(json!({"objectID":"pin","conditions":[{"pattern":"featured","anchoring":"is"}],"consequence":consequence})).unwrap());
        rules.save(&tmp.path().join("keys/rules.json")).unwrap();
        let app = router(state);
        let response = call(
            &app,
            "/1/indexes/keys/query",
            Some(json!({"query":"featured","filters":"region:eu"})),
            &[(FORCE, forced(&["tenant:red"]))],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let expected = if filter_promotes == Some(true) {
            vec![]
        } else {
            vec!["a"]
        };
        assert_eq!(ids(&body), expected);
        assert_eq!(body["nbHits"], expected.len());
    }
}

#[tokio::test]
async fn key_header_forced_filter_rejects_resolved_neural_and_hybrid_modes() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(Arc::clone(&state));
    for body in [
        json!({"mode":"neuralSearch"}),
        json!({"hybrid":{"semanticRatio":0.5,"embedder":"default"}}),
    ] {
        for path in [
            "/1/indexes/keys/query",
            "/1/indexes/*/queries",
            "/1/indexes/keys/facets/brand/query",
            "/1/indexes/keys/facets/brand/searchForFacetValues",
        ] {
            let request = if path.ends_with("/queries") {
                let mut operand = body.clone();
                operand["indexName"] = json!("keys");
                json!({"requests":[operand]})
            } else {
                body.clone()
            };
            assert_eq!(
                call(
                    &app,
                    path,
                    Some(request),
                    &[(FORCE, forced(&["tenant:red"]))]
                )
                .await
                .status(),
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
        let mut operand = body.clone();
        operand["indexName"] = json!("keys");
        operand["type"] = json!("facet");
        operand["facet"] = json!("brand");
        assert_eq!(
            call(
                &app,
                "/1/indexes/*/queries",
                Some(json!({"requests":[operand]})),
                &[(FORCE, forced(&["tenant:red"]))]
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut settings = (*state.manager.get_settings("keys").unwrap()).clone();
    settings.mode = Some(flapjack::index::settings::IndexMode::NeuralSearch);
    save_index_settings(&state, "keys", &settings);
    assert_eq!(
        call(
            &app,
            "/1/indexes/keys/query",
            Some(json!({})),
            &[(FORCE, forced(&["tenant:red"]))]
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let keyword = call(
        &app,
        "/1/indexes/keys/query",
        Some(json!({"mode":"keywordSearch"})),
        &[(FORCE, forced(&["tenant:red"]))],
    )
    .await;
    assert_eq!(keyword.status(), StatusCode::OK);
    assert_eq!(ids(&body_json(keyword).await), vec!["a", "c"]);
}

#[tokio::test]
async fn key_header_forced_filter_rejects_a_neural_interleaving_arm() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    state.manager.create_tenant("neural-arm").unwrap();
    save_index_settings(
        &state,
        "neural-arm",
        &flapjack::index::settings::IndexSettings {
            mode: Some(flapjack::index::settings::IndexMode::NeuralSearch),
            ..Default::default()
        },
    );
    let store = state.experiment_store.as_ref().unwrap();
    store
        .create(interleaving_experiment("header-arm", "keys", "neural-arm"))
        .unwrap();
    store.start("header-arm").unwrap();
    let response = call(
        &router(state),
        "/1/indexes/keys/query",
        Some(json!({"query":"trail"})),
        &[(FORCE, forced(&["tenant:red"]))],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

macro_rules! unreadable_policy_test {
    ($name:ident, $path:expr, $body:expr) => {
        #[tokio::test]
        async fn $name() {
            for failure in ["corrupt", "directory", "dangling-symlink"] {
                let tmp = TempDir::new().unwrap();
                let state = fixture(&tmp);
                seed(&state).await;
                let path = tmp.path().join("keys/settings.json");
                match failure {
                    "corrupt" => std::fs::write(&path, "{invalid").unwrap(),
                    "directory" => {
                        std::fs::remove_file(&path).unwrap();
                        std::fs::create_dir(&path).unwrap();
                    }
                    _ => {
                        #[cfg(unix)]
                        {
                            std::fs::remove_file(&path).unwrap();
                            std::os::unix::fs::symlink("absent-policy", &path).unwrap();
                        }
                        #[cfg(not(unix))]
                        {
                            continue;
                        }
                    }
                }
                state.manager.invalidate_settings_cache("keys");
                let response = call(&router(state), $path, $body, &[(HIDE, "true".into())]).await;
                assert!(
                    response.status().is_server_error(),
                    "{failure} policy must fail closed: {}",
                    response.status()
                );
                assert!(!response.headers().contains_key(APPLIED));
            }
        }
    };
}
unreadable_policy_test!(
    key_header_policy_failure_post_search,
    "/1/indexes/keys/query",
    Some(json!({"query":"trail"}))
);
unreadable_policy_test!(
    key_header_policy_failure_get_search,
    "/1/indexes/keys?query=trail",
    None
);
unreadable_policy_test!(
    key_header_policy_failure_batch_search,
    "/1/indexes/*/queries",
    Some(json!({"requests":[{"indexName":"keys","query":"trail"}]}))
);
unreadable_policy_test!(
    key_header_policy_failure_browse,
    "/1/indexes/keys/browse",
    Some(json!({}))
);
unreadable_policy_test!(
    key_header_policy_failure_get_object,
    "/1/indexes/keys/a",
    None
);
unreadable_policy_test!(
    key_header_policy_failure_get_objects,
    "/1/indexes/*/objects",
    Some(json!({"requests":[{"indexName":"keys","objectID":"a"}]}))
);
unreadable_policy_test!(
    key_header_policy_failure_batch_facet,
    "/1/indexes/*/queries",
    Some(json!({"requests":[{"indexName":"keys","type":"facet","facet":"brand"}]}))
);

#[tokio::test]
async fn key_header_hide_rejects_interleaved_indexes_with_different_policies() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    state.manager.create_tenant("variant").unwrap();
    save_index_settings(
        &state,
        "variant",
        &flapjack::index::settings::IndexSettings {
            unretrievable_attributes: Some(vec!["variantSecret".into()]),
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            "variant",
            vec![Document::from_json(
                &json!({"objectID":"variant-id","title":"trail","variantSecret":"private"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    let store = state.experiment_store.as_ref().unwrap();
    store
        .create(interleaving_experiment("privacy-arms", "keys", "variant"))
        .unwrap();
    store.start("privacy-arms").unwrap();
    let app = router(state);
    let control = call(
        &app,
        "/1/indexes/keys/query",
        Some(json!({"query":"trail"})),
        &[],
    )
    .await;
    assert_eq!(control.status(), StatusCode::OK);
    assert!(records(&body_json(control).await)
        .iter()
        .any(|v| v["variantSecret"] == "private"));
    let response = call(
        &app,
        "/1/indexes/keys/query",
        Some(json!({"query":"trail"})),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(APPLIED));
}

#[tokio::test]
async fn key_header_nested_metadata_is_redacted_over_http() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    let body = json!({"query":"trail", "attributesToHighlight":["*"], "attributesToSnippet":["profile:5"]});
    let control =
        body_json(call(&app, "/1/indexes/keys/query", Some(body.clone()), &[]).await).await;
    assert_eq!(
        ids(&control),
        vec!["a", "b", "c"],
        "nonempty nested positive control"
    );
    for hit in records(&control) {
        assert!(
            hit["_highlightResult"]["profile"]["email"]["value"]
                .as_str()
                .is_some(),
            "nested positive control: {hit}"
        );
        assert!(
            hit["_snippetResult"]["profile"]["email"]["value"]
                .as_str()
                .is_some(),
            "nested snippet positive control: {hit}"
        );
    }
    let response = call(
        &app,
        "/1/indexes/keys/query",
        Some(body),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable");
    let restricted = body_json(response).await;
    assert_eq!(
        ids(&restricted),
        ids(&control),
        "redaction preserves every hit"
    );
    for hit in records(&restricted) {
        for metadata in ["_highlightResult", "_snippetResult"] {
            assert!(hit[metadata]["profile"].get("email").is_none(), "{hit}");
            assert!(
                hit[metadata]["profile"]["name"]["value"].as_str().is_some(),
                "public sibling survives: {hit}"
            );
        }
    }
}

#[tokio::test]
async fn key_header_ack_survives_real_router_and_middleware() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let key_store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "fixture-admin",
    ));
    let app = crate::router::build_router(
        state,
        Some(key_store),
        AnalyticsCollector::new(test_analytics_config(&tmp)),
        Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
        tmp.path(),
        crate::router::RouterConfig {
            cors_mode: crate::startup::CorsMode::LoopbackOnly,
            disable_dashboard: false,
            replication_api_key: None,
            api_profile: crate::api_profile::ApiProfile::Full,
        },
    );
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/1/indexes/keys/query")
        .header("content-type", "application/json")
        .header("x-algolia-api-key", "fixture-admin")
        .header("x-algolia-application-id", "keys-control")
        .header(HIDE, "true")
        .header(FORCE, forced(&["tenant:red"]))
        .body(Body::from(json!({"query":"trail"}).to_string()))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable,forced-filters");
    let body = body_json(response).await;
    assert_eq!(ids(&body), vec!["a", "c"]);
    assert!(records(&body).iter().all(|hit| hit.get("secret").is_none()));
}

#[tokio::test]
async fn key_header_genuine_settings_absence_is_not_a_load_failure() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    std::fs::remove_file(tmp.path().join("keys/settings.json")).unwrap();
    state.manager.invalidate_settings_cache("keys");
    let response = call(
        &router(state),
        "/1/indexes/keys/a",
        None,
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable");
    assert_eq!(body_json(response).await["secret"], "hidden trail");
}

#[path = "key_replica_restrictions.rs"]
mod replica_policy_tests;

fn searchable_restriction_wire(request: &Value, mode: &str) -> (&'static str, Value) {
    let params = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(request.as_object().unwrap().iter().map(|(name, value)| {
            (
                name,
                if name == "restrictSearchableAttributes" && mode.starts_with("csv") {
                    value
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|value| value.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string())
                },
            )
        }))
        .finish();
    match mode {
        "encoded" | "csv" => ("/1/indexes/restrict/query", json!({"params":params})),
        "multi" | "csv_multi" => (
            "/1/indexes/restrict/queries",
            json!({"requests":[{"indexName":"restrict","params":params}]}),
        ),
        _ => ("/1/indexes/restrict/query", request.clone()),
    }
}

#[tokio::test]
async fn unavailable_searchable_restrictions_never_widen_text_matches() {
    for configured in [None, Some(vec!["title".to_string()])] {
        let tmp = TempDir::new().unwrap();
        let state = make_basic_search_state(&tmp);
        state.manager.create_tenant("restrict").unwrap();
        save_index_settings(
            &state,
            "restrict",
            &flapjack::index::settings::IndexSettings {
                searchable_attributes: configured.clone(),
                custom_ranking: Some(vec!["asc(order)".into()]),
                ..Default::default()
            },
        );
        let rows = [
            json!({"objectID":"a","order":1,"title":"needle","description":"other","brand":{"name":"Acme"}}),
            json!({"objectID":"b","order":2,"title":"other","description":"needle","brand":{"name":"Other"}}),
            json!({"objectID":"c","order":3,"title":"quiet","description":"still","brand":{"name":"Acme"}}),
        ];
        state
            .manager
            .add_documents_sync(
                "restrict",
                rows.iter()
                    .map(|row| Document::from_json(row).unwrap())
                    .collect(),
            )
            .await
            .unwrap();
        let app = router(state);
        for (query, restriction, expected) in [
            ("needle", json!(["missing"]), vec![]),
            ("needle", json!(["title "]), vec![]),
            ("needle", json!(["unordered(title)"]), vec![]),
            ("needle", json!(["", ""]), vec![]),
            ("needle", json!(["title"]), vec!["a"]),
            ("needle", json!(["missing", "title"]), vec!["a"]),
            (
                "needle",
                json!([]),
                if configured.is_some() {
                    vec!["a"]
                } else {
                    vec!["a", "b"]
                },
            ),
            ("", json!(["missing"]), vec!["a", "b", "c"]),
            (
                "needle",
                json!(["description"]),
                if configured.is_some() {
                    vec![]
                } else {
                    vec!["b"]
                },
            ),
            (
                "Acme",
                json!(["brand.name"]),
                if configured.is_some() {
                    vec![]
                } else {
                    vec!["a", "c"]
                },
            ),
        ] {
            for mode in ["json", "encoded", "multi", "csv", "csv_multi"] {
                let request = json!({"query":query,"restrictSearchableAttributes":restriction,"attributesToHighlight":[]});
                let (path, body) = searchable_restriction_wire(&request, mode);
                let response = call(&app, path, Some(body), &[]).await;
                let status = response.status();
                let response = body_json(response).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "configured={configured:?}, mode={mode}, request={request}: {response}"
                );
                let result = if mode == "multi" || mode == "csv_multi" {
                    &response["results"][0]
                } else {
                    &response
                };
                let ids: Vec<_> = result["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|h| h["objectID"].as_str().unwrap())
                    .collect();
                assert_eq!(ids,expected,"searchable restriction widened: configured={configured:?}, mode={mode}, request={request}");
            }
        }
    }
}
