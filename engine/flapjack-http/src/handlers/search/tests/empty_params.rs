use super::*;
use crate::auth::{generate_secured_api_key, ApiKey, KeyStore};
use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};

const ADMIN: &str = "empty-params-fixture-admin";
const INDEX: &str = "empty-params";
struct Fixture {
    root: TempDir,
    state: Arc<AppState>,
    app: Router,
    keys: Arc<KeyStore>,
}
impl Fixture {
    async fn new() -> Self {
        let root = TempDir::new().unwrap();
        let keys = Arc::new(KeyStore::load_or_create(root.path(), ADMIN));
        let mut state = TestStateBuilder::new(&root).with_analytics().build();
        state.key_store = Some(keys.clone());
        let state = Arc::new(state);
        state.manager.create_tenant(INDEX).unwrap();
        save_index_settings(
            &state,
            INDEX,
            &flapjack::index::settings::IndexSettings {
                attributes_for_faceting: vec!["searchable(color)".into(), "region".into()],
                ..Default::default()
            },
        );
        let docs = [("a", "red", "us"), ("b", "blue", "us"), ("c", "red", "eu")]
            .into_iter().map(|(id, color, region)| Document::from_json(&json!({
                "objectID":id,"title":"shoe","color":color,"region":region,
                "price":if id == "c" { 0 } else { 10 }, "_tags":if id == "a" { vec![] } else { vec!["sale"] }
            })).unwrap()).collect();
        state.manager.add_documents_sync(INDEX, docs).await.unwrap();
        let app =
            build_test_router_for_state(state.clone(), &root, Some(keys.clone()), root.path());
        Self {
            root,
            state,
            app,
            keys,
        }
    }
    async fn call(&self, suffix: &str, body: Option<Value>, key: &str) -> (StatusCode, Value) {
        let path = if suffix.starts_with("/1/") {
            suffix.into()
        } else {
            format!("/1/indexes/{INDEX}{suffix}")
        };
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(if body.is_some() { "POST" } else { "GET" })
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("x-algolia-application-id", "fixture")
                    .header("x-algolia-api-key", key)
                    .body(
                        body.map(|b| Body::from(b.to_string()))
                            .unwrap_or_else(Body::empty),
                    )
                    .unwrap(),
            )
            .await
            .unwrap();
        (response.status(), body_json(response).await)
    }
    async fn search(&self, body: Value, key: &str, count: u64) -> Value {
        let (status, result) = self.call("/query", Some(body.clone()), key).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "expected 200, not 400: {body}: {result}"
        );
        assert_eq!(
            result["nbHits"], count,
            "wrong hit count for {body}: {result}"
        );
        result
    }
    fn key(&self, params: &str) -> String {
        let key: ApiKey = serde_json::from_value(json!({
            "hash":"", "salt":"", "createdAt":0, "acl":["search"], "queryParameters":params
        }))
        .unwrap();
        self.keys.create_key(key).1
    }
}

#[tokio::test]
async fn blank_filters_read_routes_and_other_restrictions() {
    let f = Fixture::new().await;
    for text in ["", " \t\n "] {
        f.search(json!({"filters":text}), ADMIN, 3).await;
        for restriction in [
            json!({"facetFilters":["color:red"]}),
            json!({"numericFilters":["price > 0"]}),
            json!({"tagFilters":["sale"]}),
        ] {
            let control = f.search(restriction.clone(), ADMIN, 2).await;
            let mut request = restriction;
            request["filters"] = json!(text);
            let after = f
                .search(request, ADMIN, control["nbHits"].as_u64().unwrap())
                .await;
            assert_eq!(
                after["hits"], control["hits"],
                "blank SQL must preserve another restriction"
            );
        }
        let params = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("filters", text)
            .finish();
        f.search(json!({"params":params}), ADMIN, 3).await;
        let (status, result) = f.call(&format!("?{params}"), None, ADMIN).await;
        assert_eq!(
            (status, result["nbHits"].clone()),
            (StatusCode::OK, json!(3)),
            "GET: {result}"
        );
        let (status, result) = f
            .call(
                "/1/indexes/*/queries",
                Some(json!({"requests":[
                    {"indexName":INDEX,"filters":text}, {"indexName":INDEX,"params":params}
                ]})),
                ADMIN,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "batch: {result}");
        for result in result["results"].as_array().unwrap() {
            assert_eq!(result["nbHits"], 3);
        }
        let (status, result) = f
            .call("/browse", Some(json!({"filters":text})), ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "browse: {result}");
        assert_eq!(result["hits"].as_array().unwrap().len(), 3);
        for request in [json!({"filters":text}), json!({"params":params})] {
            let (status, result) = f.call("/facets/color/query", Some(request), ADMIN).await;
            assert_eq!(status, StatusCode::OK, "facet search: {result}");
            assert_eq!(result["facetHits"].as_array().unwrap().len(), 2);
            assert_eq!(
                result["facetHits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v["count"].as_u64().unwrap())
                    .sum::<u64>(),
                3
            );
        }
    }
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn documented_empty_lists_keep_their_meaning() {
    let f = Fixture::new().await;
    for field in [
        "facetFilters",
        "numericFilters",
        "optionalFilters",
        "tagFilters",
    ] {
        for value in [json!(""), json!([]), json!([[]]), Value::Null] {
            f.search(json!({field:value}), ADMIN, 3).await;
        }
    }
    for field in [
        "facets",
        "attributesToHighlight",
        "attributesToSnippet",
        "restrictSearchableAttributes",
        "ruleContexts",
        "analyticsTags",
        "insideBoundingBox",
        "insidePolygon",
    ] {
        f.search(json!({field:[]}), ADMIN, 3).await;
    }
    let result = f
        .search(
            json!({"attributesToRetrieve":[],"attributesToHighlight":[],"attributesToSnippet":[]}),
            ADMIN,
            3,
        )
        .await;
    for hit in result["hits"].as_array().unwrap() {
        assert_eq!(
            hit.as_object().unwrap().len(),
            1,
            "[] must retain objectID-only retrieval: {hit}"
        );
    }
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn blank_rule_conditions_and_consequences_are_absent() {
    let f = Fixture::new().await;
    let mut rules = flapjack::index::rules::RuleStore::new();
    for rule in [
        json!({"objectID":"blank","conditions":[{"pattern":"shoe","anchoring":"is","filters":" \t"}],
        "consequence":{"params":{"filters":" \n"},"userData":{"blankMatched":true}}}),
        json!({"objectID":"real","conditions":[{"pattern":"shoe","anchoring":"is"}],
        "consequence":{"params":{"filters":"color:red"}}}),
    ] {
        rules.insert(serde_json::from_value(rule).unwrap());
    }
    rules
        .save(&f.root.path().join(INDEX).join("rules.json"))
        .unwrap();
    let result = f.search(json!({"query":"shoe"}), ADMIN, 2).await;
    assert!(
        result["userData"]
            .as_array()
            .is_some_and(|values| values.iter().any(|v| v["blankMatched"] == true)),
        "blank condition must match: {result}"
    );
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn blank_recommend_filter_condition_matches_empty_query_parameters() {
    let f = Fixture::new().await;
    flapjack::recommend::rules::save_rules_batch(
        &f.state.manager.base_path,
        INDEX,
        "trending-items",
        vec![
            serde_json::from_value(json!({"objectID":"blank","condition":{"filters":" \t"},
            "consequence":{"promote":[{"objectID":"a","position":0}],"params":{"filters":""}}}))
            .unwrap(),
        ],
        false,
    )
    .unwrap();
    for params in [
        json!({}),
        json!({"filters":""}),
        json!({"filters":" \t"}),
        json!({"filters":null}),
    ] {
        let (status, result) = f.call("/1/indexes/*/recommendations", Some(json!({"requests":[{
            "indexName":INDEX,"model":"trending-items","threshold":0,"queryParameters":params
        }]})), ADMIN).await;
        assert_eq!(status, StatusCode::OK, "recommend: {result}");
        assert_eq!(
            result["results"][0]["hits"][0]["objectID"], "a",
            "blank condition wrongly suppressed promotion: {result}"
        );
    }
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn empty_delete_restrictions_refuse_every_request_spelling_without_a_task() {
    let f = Fixture::new().await;
    for request in [
        json!({}),
        json!({"filters":""}),
        json!({"filters":" \t"}),
        json!({"filters":null}),
        json!({"filters":[]}),
        json!({"filters":[[]]}),
        json!({"filters":[""]}),
        json!({"params":"filters="}),
        json!({"queryParameters":{"filters":""}}),
        json!({"facetFilters":[]}),
        json!({"numericFilters":[[]]}),
        json!({"tagFilters":[]}),
        json!({"filters":"","facetFilters":[],"numericFilters":[],"tagFilters":[]}),
    ] {
        let (status, result) = f.call("/deleteByQuery", Some(request.clone()), ADMIN).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "empty delete must refuse: {request}: {result}"
        );
        assert!(
            result.get("taskID").is_none(),
            "refused deletion must not enqueue: {result}"
        );
    }
    for suffix in [
        "/deleteByQuery?filters=",
        "/deleteByQuery?params=filters%3D",
    ] {
        let (status, result) = f.call(suffix, Some(json!({})), ADMIN).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "empty delete query string must refuse: {result}"
        );
    }
    for path in ["/batch", "/1/indexes/*/batch"] {
        let (status, result) = f
            .call(
                path,
                Some(json!({"requests":[{
                    "action":"deleteByQuery","indexName":INDEX,"body":{"filters":""}
                }]})),
                ADMIN,
            )
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "batch delete must refuse: {result}"
        );
    }
    f.search(json!({}), ADMIN, 3).await;
    f.state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn signed_empty_filters_never_widen_parent_or_other_parts_and_bad_forced_filter_refuses() {
    let f = Fixture::new().await;
    let parent = f.key("filters=color%3Ared&filters=");
    for params in [
        "filters=",
        "filters=+%09&facetFilters=%5B%22region%3Aus%22%5D",
        "filters=region%3Aus&filters=",
    ] {
        let signed = generate_secured_api_key(&parent, params);
        let expected = if params == "filters=" { 2 } else { 1 };
        for request in [json!({}), json!({"filters":" \t"})] {
            let result = f.search(request, &signed, expected).await;
            assert!(result["hits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["color"] == "red"));
        }
    }
    let signed = generate_secured_api_key(&parent, "filters=&filters=region%3Aeu");
    f.search(
        json!({"filters":"","facetFilters":["region:us"]}),
        &signed,
        0,
    )
    .await;
    for key in [
        f.key("filters=(&filters="),
        generate_secured_api_key(&parent, "filters=(&filters="),
    ] {
        let (status, result) = f.call("/query", Some(json!({"filters":""})), &key).await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::FORBIDDEN,
            "unreadable key restriction must refuse: {status}: {result}"
        );
    }
    f.state.manager.graceful_shutdown().await;
}
