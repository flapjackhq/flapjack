//! Facet queries must leave runtime workers available and honor search parameters.
use super::*;
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
    routing::{get, post, put},
    Router,
};
use flapjack::types::Document;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

struct Gate {
    entered: mpsc::Sender<()>,
    released: Mutex<bool>,
    release: Condvar,
}
static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();

pub(super) fn hold_search(index: &str) {
    let gate = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(index)
        .cloned();
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        let released = gate.released.lock().unwrap();
        drop(
            gate.release
                .wait_while(released, |released| !*released)
                .unwrap(),
        );
    }
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(crate::handlers::health::health))
        .route("/1/indexes/:indexName/query", post(crate::handlers::search))
        .route(
            "/1/indexes/:indexName/rules/:objectID",
            put(crate::handlers::rules::save_rule),
        )
        .route(
            "/1/indexes/:indexName/synonyms/:objectID",
            put(crate::handlers::synonyms::save_synonym),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(search_facet_values),
        )
        .route(
            "/1/indexes/:indexName/queries",
            post(crate::handlers::search::batch_search),
        )
        .with_state(state)
}

async fn fixture_state(index: &str) -> (TempDir, Arc<AppState>) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    state.manager.create_tenant(index).unwrap();
    IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attributes_for_faceting: vec!["searchable(brand)".into(), "category".into()],
        ..Default::default()
    }
    .save(tmp.path().join(index).join("settings.json"))
    .unwrap();
    state.manager.invalidate_settings_cache(index);
    let docs = [
        json!({"objectID":"1", "title":"phone", "brand":"Acme", "category":"mobile", "price":10, "_tags":["near"], "_geoloc":{"lat":40.0,"lng":-74.0}}),
        json!({"objectID":"2", "title":"camera", "brand":"Beta", "category":"mobile", "price":20, "_tags":["far"], "_geoloc":{"lat":50.0,"lng":-74.0}}),
        json!({"objectID":"3", "title":"phone", "brand":"Zen", "category":"audio", "price":30, "_tags":["far"], "_geoloc":{"lat":50.0,"lng":-74.0}}),
        json!({"objectID":"4", "title":"phone", "brand":"Acme", "category":"mobile", "price":40, "_tags":["near"], "_geoloc":{"lat":40.05,"lng":-74.0}}),
    ]
    .iter()
    .map(|v| Document::from_json(v).unwrap())
    .collect();
    // This helper waits for terminal task publication before reading.
    state.manager.add_documents_sync(index, docs).await.unwrap();
    (tmp, state)
}

async fn fixture(index: &str) -> (TempDir, Router) {
    let (tmp, state) = fixture_state(index).await;
    (tmp, router(state))
}

async fn ordinary_facets(app: Router, index: &str, mut params: Value) -> Value {
    params["hitsPerPage"] = json!(0);
    search_facets(app, index, params).await
}

async fn search_facets(app: Router, index: &str, mut params: Value) -> Value {
    params["facets"] = json!(["brand"]);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/1/indexes/{index}/query"))
                .header("content-type", "application/json")
                .body(Body::from(params.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{params}: {body}");
    if body["facets"]["brand"].is_null() {
        // Ordinary search omits empty facet blocks. Accept omission only for
        // a proven empty matching set, never as a missing nonempty result.
        assert_eq!(body["nbHits"], 0, "{body}");
        assert_eq!(body["exhaustiveNbHits"], true, "{body}");
        json!({})
    } else {
        body["facets"]["brand"].clone()
    }
}

fn facet_map(body: &Value) -> Value {
    Value::Object(
        body["facetHits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (hit["value"].as_str().unwrap().into(), hit["count"].clone()))
            .collect(),
    )
}

async fn call(app: Router, index: &str, inline: bool, mut params: Value) -> Value {
    let uri = if inline {
        params["indexName"] = json!(index);
        params["type"] = json!("facet");
        params["facet"] = json!("brand");
        params = json!({"requests":[params]});
        "/1/indexes/*/queries".to_owned()
    } else {
        format!("/1/indexes/{index}/facets/brand/query")
    };
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(params.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    if inline {
        body["results"][0].clone()
    } else {
        body
    }
}

fn runtime_progress(inline: bool, settings_read: bool) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let index = match (inline, settings_read) {
        (true, true) => "facet-inline-settings-workers",
        (false, true) => "facet-direct-settings-workers",
        (true, false) => "facet-inline-workers",
        (false, false) => "facet-direct-workers",
    };
    let gate_key = if settings_read {
        format!("settings:{index}")
    } else {
        index.into()
    };
    let (_tmp, app) = runtime.block_on(fixture(index));
    let (entered, entries) = mpsc::channel();
    let gate = Arc::new(Gate {
        entered,
        released: Mutex::new(false),
        release: Condvar::new(),
    });
    GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(gate_key.clone(), gate.clone());
    let calls: Vec<_> = (0..2)
        .map(|_| {
            let app = app.clone();
            runtime.spawn(async move { call(app, index, inline, json!({"facetQuery":""})).await })
        })
        .collect();
    let both_entered = (0..2).all(|_| entries.recv_timeout(Duration::from_secs(5)).is_ok());
    let (answer, answered) = mpsc::channel();
    let start = Instant::now();
    let health_task = runtime.spawn(async move {
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        answer.send((response.status(), start.elapsed())).unwrap();
    });
    let health = answered.recv_timeout(Duration::from_millis(100));
    // Always release and join before asserting, including on the old blocked route.
    *gate.released.lock().unwrap() = true;
    gate.release.notify_all();
    for task in calls {
        runtime.block_on(task).unwrap();
    }
    runtime.block_on(health_task).unwrap();
    GATES.get().unwrap().lock().unwrap().remove(&gate_key);
    assert!(
        both_entered,
        "both real facet handlers must reach the held search"
    );
    let (status, elapsed) = health.expect("facet searches blocked the health request for 100 ms");
    assert_eq!(status, StatusCode::OK);
    assert!(
        elapsed < Duration::from_millis(100),
        "health took {elapsed:?}"
    );
}

#[test]
fn direct_facet_search_keeps_runtime_responsive() {
    runtime_progress(false, false);
}
#[test]
fn inline_facet_search_keeps_runtime_responsive() {
    runtime_progress(true, false);
}

async fn parameter_cases(inline: bool) {
    let index = if inline {
        "facet-inline-params"
    } else {
        "facet-direct-params"
    };
    let (_tmp, app) = fixture(index).await;
    for (params, expected) in [
        (json!({"filters":"category:audio"}), json!({"Zen":1})),
        (
            json!({"numericFilters":["price<30"]}),
            json!({"Acme":1,"Beta":1}),
        ),
        (json!({"tagFilters":["near"]}), json!({"Acme":2})),
        (
            json!({"query":"phone", "params":"query=camera"}),
            json!({"Beta":1}),
        ),
        (
            json!({"facetQuery":"", "query":"camera"}),
            json!({"Beta":1}),
        ),
        (
            json!({"facetQuery":"", "facetFilters":["category:audio"]}),
            json!({"Zen":1}),
        ),
        (
            json!({"facetQuery":"", "query":"phone", "facetFilters":["category:mobile"]}),
            json!({"Acme":2}),
        ),
        (
            json!({"facetQuery":"", "params":"query=phone&facetFilters=%5B%22category%3Amobile%22%5D"}),
            json!({"Acme":2}),
        ),
        (
            json!({"facetQuery":"", "params":"query=camera"}),
            json!({"Beta":1}),
        ),
        (
            json!({"facetQuery":"", "params":"facetFilters=%5B%22category%3Aaudio%22%5D"}),
            json!({"Zen":1}),
        ),
    ] {
        let ordinary = ordinary_facets(app.clone(), index, params.clone()).await;
        assert_eq!(ordinary, expected, "ordinary matching control: {params}");
        let body = call(app.clone(), index, inline, params.clone()).await;
        let actual: serde_json::Map<String, Value> = body["facetHits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (hit["value"].as_str().unwrap().into(), hit["count"].clone()))
            .collect();
        assert_eq!(
            Value::Object(actual),
            expected,
            "inline={inline} params={params}: {body}"
        );
    }
}

#[tokio::test]
async fn direct_facet_search_applies_query_and_facet_filters() {
    parameter_cases(false).await;
}
#[tokio::test]
async fn inline_facet_search_applies_query_and_facet_filters() {
    parameter_cases(true).await;
}

async fn modifier_cases(inline: bool) {
    let index = if inline {
        "facet-inline-modifiers"
    } else {
        "facet-direct-modifiers"
    };
    let (_tmp, app) = fixture(index).await;
    let mut mismatches = Vec::new();
    for (params, expected) in [
        (
            json!({"insideBoundingBox":[40.1,-74.1,39.9,-73.9]}),
            json!({"Acme":2}),
        ),
        (json!({"query":"phne", "typoTolerance":false}), json!({})),
        (json!({"query":"pho", "queryType":"prefixNone"}), json!({})),
    ] {
        let ordinary = ordinary_facets(app.clone(), index, params.clone()).await;
        assert_eq!(ordinary, expected, "ordinary matching control: {params}");
        let body = call(app.clone(), index, inline, params.clone()).await;
        let actual: serde_json::Map<String, Value> = body["facetHits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (hit["value"].as_str().unwrap().into(), hit["count"].clone()))
            .collect();
        if Value::Object(actual.clone()) != expected {
            mismatches.push(format!(
                "{params}: expected {expected}, got {}",
                Value::Object(actual)
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "inline={inline}: {}",
        mismatches.join("; ")
    );
}

#[tokio::test]
async fn direct_facet_values_honor_geo_typo_and_prefix_options() {
    modifier_cases(false).await;
}
#[tokio::test]
async fn inline_facet_values_honor_geo_typo_and_prefix_options() {
    modifier_cases(true).await;
}

#[tokio::test]
async fn direct_facet_values_validate_the_same_query_limit_as_search() {
    // The limit counts raw bytes. Whitespace proves the missing guard without
    // constructing a huge fuzzy automaton on the pre-fix handler.
    let index = "facet-query-limit";
    let (_tmp, app) = fixture(index).await;
    for path in [
        format!("/1/indexes/{index}/query"),
        format!("/1/indexes/{index}/facets/brand/query"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(&path)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"query":" ".repeat(100_000), "facetQuery":""}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert!(body["message"].as_str().unwrap().contains("512"), "{body}");
    }
}

async fn dictionary_case(inline: bool) {
    use flapjack::dictionaries::{BatchDictionaryRequest, DictionaryName};
    let index = if inline {
        "facet-inline-dictionary"
    } else {
        "facet-direct-dictionary"
    };
    let (_tmp, state) = fixture_state(index).await;
    let mutation: BatchDictionaryRequest = serde_json::from_value(json!({"requests":[{
        "action":"addEntry", "body":{"objectID":"facet-stop-phone", "language":"en", "word":"phone", "state":"enabled", "type":"custom"}
    }]})).unwrap();
    state
        .dictionary_manager
        .batch("facet-app", DictionaryName::Stopwords, &mutation)
        .unwrap();
    let app = router(state).layer(axum::Extension(crate::auth::AuthenticatedAppId(
        "facet-app".into(),
    )));
    let params = json!({"query":"phone camera", "removeStopWords":true, "queryLanguages":["en"]});
    let expected = ordinary_facets(app.clone(), index, params.clone()).await;
    assert_eq!(expected, json!({"Beta":1}));
    let answer = call(app, index, inline, params).await;
    assert_eq!(
        facet_map(&answer),
        expected,
        "facet execution lost the caller's dictionary"
    );
}

#[tokio::test]
async fn direct_facet_values_use_the_callers_dictionary() {
    dictionary_case(false).await;
}
#[tokio::test]
async fn inline_facet_values_use_the_callers_dictionary() {
    dictionary_case(true).await;
}

#[test]
fn direct_settings_read_keeps_runtime_responsive() {
    runtime_progress(false, true);
}
#[test]
fn inline_settings_read_keeps_runtime_responsive() {
    runtime_progress(true, true);
}

async fn dictionary_cache_case(inline: bool) {
    use flapjack::dictionaries::{BatchDictionaryRequest, DictionaryName};
    let index = if inline {
        "facet-inline-cache-scope"
    } else {
        "facet-direct-cache-scope"
    };
    let (_tmp, state) = fixture_state(index).await;
    let scoped = |application: &str| {
        router(Arc::clone(&state)).layer(axum::Extension(crate::auth::AuthenticatedAppId(
            application.into(),
        )))
    };
    let other_dictionary: BatchDictionaryRequest = serde_json::from_value(json!({"requests":[{
        "action":"addEntry", "body":{"objectID":"other-stop-camera", "language":"en", "word":"camera", "state":"enabled", "type":"custom"}
    }]})).unwrap();
    state
        .dictionary_manager
        .batch("cache-app-b", DictionaryName::Stopwords, &other_dictionary)
        .unwrap();
    let first = scoped("cache-app-a");
    let second = scoped("cache-app-b");
    let params = json!({"facetQuery":""});
    let expected = json!({"Acme":2,"Beta":1,"Zen":1});
    assert_eq!(
        facet_map(&call(first.clone(), index, inline, params.clone()).await),
        expected
    );
    assert!(
        !state.manager.facet_cache.is_empty(),
        "compatible facet request must populate cache"
    );
    // An unmistakable cached count proves reuse, rather than another scan.
    let entries: Vec<_> = state
        .manager
        .facet_cache
        .iter()
        .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
        .collect();
    for (key, mut entry) in entries {
        let cached = Arc::make_mut(&mut entry);
        cached.0 = Instant::now();
        for value in cached.2.values_mut().flatten() {
            value.count = 73;
        }
        state.manager.facet_cache.insert(key, entry);
    }
    let cached = call(first.clone(), index, inline, params.clone()).await;
    assert_eq!(
        facet_map(&cached)["Acme"],
        73,
        "same application must reuse its cache"
    );
    assert_eq!(
        facet_map(&call(second, index, inline, params.clone()).await),
        expected,
        "another application's request must not reuse the first application's entry"
    );
    assert_eq!(
        facet_map(&call(first.clone(), index, inline, params.clone()).await)["Acme"],
        73,
        "the second application must not overwrite the first application's entry"
    );
    assert_eq!(
        facet_map(
            &call(
                first.clone(),
                index,
                inline,
                json!({"decompoundQuery":false})
            )
            .await
        ),
        expected,
        "the non-default decompounding option must still bypass this cache"
    );
    let mutation: BatchDictionaryRequest = serde_json::from_value(json!({"requests":[{
        "action":"addEntry", "body":{"objectID":"cache-stop-phone", "language":"en", "word":"phone", "state":"enabled", "type":"custom"}
    }]})).unwrap();
    state
        .dictionary_manager
        .batch("cache-app-a", DictionaryName::Stopwords, &mutation)
        .unwrap();
    assert_eq!(
        facet_map(&call(first, index, inline, params).await),
        expected,
        "a changed admitted dictionary snapshot must not reuse its old entry"
    );
}

#[tokio::test]
async fn direct_facet_cache_is_scoped_to_the_application_and_snapshot() {
    dictionary_cache_case(false).await;
}

#[tokio::test]
async fn inline_facet_cache_is_scoped_to_the_application_and_snapshot() {
    dictionary_cache_case(true).await;
}

async fn save_resource(app: &Router, state: &AppState, index: &str, kind: &str, body: Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/1/indexes/{index}/{kind}/{}",
                    body["objectID"].as_str().unwrap()
                ))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let answer = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let id = answer["taskID"].as_i64().unwrap().to_string();
    tokio::time::timeout(
        Duration::from_secs(10),
        state.manager.wait_for_write_durable(&id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        state.manager.get_task(&id).unwrap().status,
        flapjack::types::TaskStatus::Succeeded
    );
}

#[tokio::test]
async fn facet_cache_rule_rewrite_never_contaminates_a_plain_query() {
    let index = "facet-rule-cache-collision";
    let (tmp, state) = fixture_state(index).await;
    let path = tmp.path().join(index).join("settings.json");
    let mut settings = IndexSettings::load(&path).unwrap();
    settings.searchable_attributes = Some(vec!["title".into(), "description".into()]);
    settings.save(&path).unwrap();
    state.manager.invalidate_settings_cache(index);
    let documents = [
        json!({"objectID":"title-mobile","title":"mobile","brand":"Title"}),
        json!({"objectID":"body-mobile","title":"other","description":"mobile","brand":"Body"}),
    ]
    .iter()
    .map(|body| Document::from_json(body).unwrap())
    .collect();
    state
        .manager
        .add_documents_sync(index, documents)
        .await
        .unwrap();
    let app = router(Arc::clone(&state));
    save_resource(&app, &state, index, "rules", json!({"objectID":"rewrite", "conditions":[{"anchoring":"is","pattern":"phone"}], "consequence":{"params":{"query":"mobile","restrictSearchableAttributes":["title"]}}})).await;
    let cache_window_started = std::time::Instant::now();
    assert_eq!(
        ordinary_facets(app.clone(), index, json!({"query":"phone"})).await,
        json!({"Title":1})
    );
    assert_eq!(
        ordinary_facets(app.clone(), index, json!({"query":"mobile"})).await,
        json!({"Body":1,"Title":1}),
        "plain matching must not reuse the rule's title-only counts"
    );
    // Now the plain query is cached: the rule must also refuse to read it.
    assert_eq!(
        ordinary_facets(app, index, json!({"query":"phone"})).await,
        json!({"Title":1})
    );
    assert!(
        cache_window_started.elapsed() < Duration::from_secs(5),
        "rule-cache regression was not exercised within its live TTL"
    );
}

#[tokio::test]
async fn facet_cache_split_counts_do_not_depend_on_ranked_or_zero_limit_fill_order() {
    let index = "facet-split-cache-order";
    let (tmp, state) = fixture_state(index).await;
    // Keep this a split/join control: avoid matching unrelated records by typo.
    let path = tmp.path().join(index).join("settings.json");
    let mut settings = IndexSettings::load(&path).unwrap();
    settings.min_word_size_for_1_typo = 20;
    settings.min_word_size_for_2_typos = 20;
    settings.save(&path).unwrap();
    state.manager.invalidate_settings_cache(index);
    state
        .manager
        .add_documents_sync(
            index,
            [
                json!({"objectID":"joined","title":"shoerack","brand":"Joined"}),
                json!({"objectID":"split","title":"shoe rack","brand":"Split"}),
            ]
            .iter()
            .map(|v| Document::from_json(v).unwrap())
            .collect(),
        )
        .await
        .unwrap();
    // A ranking-only optional boost takes the ordinary fallback. Tagged
    // ranking already has a separate cache key; it must not mask this case.
    let app = router(Arc::clone(&state));
    for limit in [0, 20] {
        state.manager.invalidate_facet_cache(index);
        assert_eq!(
            search_facets(
                app.clone(),
                index,
                json!({"query":"shoerack", "hitsPerPage":limit, "optionalFilters":["brand:Joined"]})
            )
            .await,
            if limit == 0 {
                json!({"Joined":1})
            } else {
                json!({"Joined":1,"Split":1})
            },
            "uncached control limit {limit}"
        );
    }
    for limits in [[20, 0], [0, 20]] {
        state.manager.invalidate_facet_cache(index);
        let began = std::time::Instant::now();
        for limit in limits.into_iter().cycle().take(4) {
            let actual = search_facets(
                app.clone(),
                index,
                json!({"query":"shoerack", "hitsPerPage":limit, "optionalFilters":["brand:Joined"]}),
            )
            .await;
            assert_eq!(
                actual,
                if limit == 0 {
                    json!({"Joined":1})
                } else {
                    json!({"Joined":1,"Split":1})
                },
                "limit {limit}"
            );
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "fill-order control exceeded cache TTL"
        );
    }
}

#[tokio::test]
async fn facet_cache_synonym_save_changes_the_next_search_counts() {
    let index = "facet-synonym-cache-save";
    let (_tmp, state) = fixture_state(index).await;
    let app = router(Arc::clone(&state));
    assert_eq!(
        ordinary_facets(app.clone(), index, json!({"query":"camera"})).await,
        json!({"Beta":1})
    );
    assert!(!state.manager.facet_cache.is_empty());
    save_resource(
        &app,
        &state,
        index,
        "synonyms",
        json!({"objectID":"camera-phone", "type":"synonym","synonyms":["camera","phone"]}),
    )
    .await;
    assert!(
        state.manager.facet_cache.is_empty(),
        "the save must invalidate counts"
    );
    assert!(
        state
            .manager
            .get_synonyms(index)
            .unwrap()
            .expand_query("camera")
            .contains(&"phone".to_string()),
        "the published synonym must expand the query"
    );
    assert_eq!(
        ordinary_facets(app.clone(), index, json!({"query":"camera"})).await,
        json!({"Acme":2,"Beta":1,"Zen":1})
    );
    // Exercise each zero-hit facet route without relying on a warm entry.
    for inline in [false, true] {
        state.manager.invalidate_facet_cache(index);
        let answer = call(app.clone(), index, inline, json!({"query":"camera"})).await;
        assert_eq!(facet_map(&answer), json!({"Acme":2,"Beta":1,"Zen":1}));
    }
}

#[tokio::test]
async fn facet_cache_rule_save_clears_existing_entries() {
    let index = "facet-rule-cache-save";
    let (_tmp, state) = fixture_state(index).await;
    let app = router(Arc::clone(&state));
    assert_eq!(
        ordinary_facets(app.clone(), index, json!({"query":"camera"})).await,
        json!({"Beta":1})
    );
    assert!(!state.manager.facet_cache.is_empty());
    save_resource(&app, &state, index, "rules", json!({"objectID":"unrelated", "conditions":[{"anchoring":"is","pattern":"phone"}], "consequence":{"params":{"query":"mobile"}}})).await;
    assert!(
        state.manager.facet_cache.is_empty(),
        "a published rule save must clear previous facet counts"
    );
}

async fn key_cache_case(inline: bool) {
    let index = if inline {
        "inline-key-cache"
    } else {
        "direct-key-cache"
    };
    let (_tmp, state) = fixture_state(index).await;
    let app = router(Arc::clone(&state));
    // Prime the unrestricted identity before admitting either restricted key.
    assert_eq!(
        facet_map(&call(app.clone(), index, inline, json!({})).await),
        json!({"Acme":2,"Beta":1,"Zen":1})
    );
    let scoped = |category: &str| {
        app.clone()
            .layer(axum::Extension(crate::auth::SecuredKeyRestrictions {
                filter: Some(
                    crate::filter_parser::parse_filter(&format!("category:{category}")).unwrap(),
                ),
                forced_params: "query=phone".into(),
                ..Default::default()
            }))
    };
    let mobile = scoped("mobile");
    let audio = scoped("audio");
    // The key's query overrides the request's camera query on both routes.
    for (restricted, expected) in [
        (mobile.clone(), json!({"Acme":2})),
        (audio, json!({"Zen":1})),
        (mobile, json!({"Acme":2})),
    ] {
        assert_eq!(
            facet_map(&call(restricted, index, inline, json!({"query":"camera"})).await),
            expected
        );
    }
    let forced_values = app.layer(axum::Extension(crate::auth::SecuredKeyRestrictions {
        forced_params: "facetQuery=Ac&maxFacetHits=1&sortFacetValuesBy=alpha".into(),
        ..Default::default()
    }));
    assert_eq!(
        facet_map(
            &call(
                forced_values,
                index,
                inline,
                json!({"facetQuery":"Z", "maxFacetHits":10, "sortFacetValuesBy":"count"})
            )
            .await
        ),
        json!({"Acme":2}),
        "key-forced facet options override request options"
    );
    assert_eq!(
        state.manager.facet_cache.len(),
        3,
        "unrestricted and each key's combined filter require separate entries"
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn direct_facet_cache_preserves_key_filters_and_forced_parameters() {
    key_cache_case(false).await;
}

#[tokio::test]
async fn inline_facet_cache_preserves_key_filters_and_forced_parameters() {
    key_cache_case(true).await;
}
