//! The prepared facet table answers only a request whose matches are every
//! live record. Every input that can narrow the matches, through the request,
//! a secured key, the forced-filters header or a rule, takes today's path
//! with today's counts; a miss would show a restricted key counts of records
//! it may not see.
use super::*;
use base64::Engine as _;

const INDEX: &str = "facet_table";
/// The same records under an index whose default is `distinct: true`.
const DISTINCT_INDEX: &str = "facet_table_distinct";

fn settings(distinct_default: bool) -> flapjack::index::settings::IndexSettings {
    flapjack::index::settings::IndexSettings {
        attributes_for_faceting: ["brand", "color", "many", "filterOnly(sku)"]
            .map(String::from)
            .to_vec(),
        attribute_for_distinct: Some("brand".into()),
        distinct: distinct_default.then_some(flapjack::index::settings::DistinctValue::Bool(true)),
        ..Default::default()
    }
}

async fn seed(state: &Arc<AppState>, tmp: &TempDir, index: &str, distinct_default: bool) {
    state.manager.create_tenant(index).unwrap();
    save_index_settings(state, index, &settings(distinct_default));
    let mut rules = flapjack::index::rules::RuleStore::new();
    for rule in [
        json!({"objectID":"hide", "conditions":[{"context":"hide"}],
               "consequence":{"hide":[{"objectID":"a"}]}}),
        json!({"objectID":"filter", "conditions":[{"context":"filter"}],
               "consequence":{"params":{"filters":"color:red"}}}),
        json!({"objectID":"geo", "conditions":[{"context":"geo"}],
               "consequence":{"params":{"aroundLatLng":"48.85,2.35","aroundRadius":50000}}}),
        json!({"objectID":"pin", "conditions":[{"context":"pin"}],
               "consequence":{"promote":[{"objectID":"e","position":0}]}}),
        json!({"objectID":"rewrite", "conditions":[{"context":"rewrite"}],
               "consequence":{"params":{"query":"lamp"}}}),
        json!({"objectID":"banner", "conditions":[{"context":"banner"}],
               "consequence":{"userData":{"banner":1}}}),
    ] {
        rules.insert(serde_json::from_value(rule).unwrap());
    }
    rules
        .save(&tmp.path().join(index).join("rules.json"))
        .unwrap();
    let paris = json!({"lat": 48.85, "lng": 2.35});
    let new_york = json!({"lat": 40.71, "lng": -74.0});
    let docs = [
        (
            "a",
            "Acme",
            "red",
            "m1",
            10,
            json!(["sale"]),
            &paris,
            "chair",
        ),
        ("b", "Acme", "blue", "m2", 20, json!([]), &paris, "lamp"),
        (
            "c",
            "Zed",
            "red",
            "m3",
            30,
            json!(["sale"]),
            &new_york,
            "chair",
        ),
        ("d", "Zed", "red", "m4", 40, json!([]), &new_york, "desk"),
        (
            "e",
            "Ikea",
            "green",
            "m5",
            50,
            json!(["sale"]),
            &new_york,
            "lamp",
        ),
        ("f", "Ikea", "red", "m1", 60, json!([]), &paris, "desk"),
    ]
    .into_iter()
    .map(|(id, brand, color, many, price, tags, geo, title)| {
        Document::from_json(&json!({
            "objectID": id, "title": title, "brand": brand, "color": color, "many": many,
            "sku": format!("sku-{id}"), "price": price, "_tags": tags, "_geoloc": geo
        }))
        .unwrap()
    })
    .collect();
    state.manager.add_documents_sync(index, docs).await.unwrap();
    assert!(state.manager.wait_for_facet_table_for_test(index));
    // `many` has 5 values: over this cap it is left out of the table.
    state.manager.build_facet_table_now_for_test(index, 3);
}

async fn call(
    app: &Router,
    index: &str,
    body: &Value,
    key_filter: Option<&str>,
    forced: Option<&[&str]>,
) -> Value {
    let mut body = body.clone();
    body["getRankingInfo"] = json!(true);
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("/1/indexes/{index}/query"))
        .header("content-type", "application/json");
    if let Some(forced) = forced {
        builder = builder.header(
            "x-flapjack-forced-filters",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(forced).unwrap()),
        );
    }
    let mut request = builder.body(Body::from(body.to_string())).unwrap();
    if let Some(filter) = key_filter {
        request
            .extensions_mut()
            .insert(crate::auth::SecuredKeyRestrictions {
                filter: Some(crate::filter_parser::parse_filter(filter).unwrap()),
                ..Default::default()
            });
    }
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{body}");
    body_json(response).await
}

/// What counting decides: nbHits, every facet count and stat, both
/// exhaustive facet flags, and the page.
fn counted(body: &Value) -> Value {
    let hits: Vec<_> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            assert!(
                hit["_rankingInfo"].is_object(),
                "ranking info must be present: {hit}"
            );
            json!([hit["objectID"], hit["_rankingInfo"]])
        })
        .collect();
    json!({
        "nbHits": body["nbHits"], "facets": body["facets"], "facets_stats": body["facets_stats"],
        "facetsCount": body["exhaustive"]["facetsCount"],
        "exhaustiveFacetsCount": body["exhaustiveFacetsCount"],
        "facetValues": body["exhaustive"]["facetValues"], "hits": hits,
    })
}

/// Review WEAK 7: with the table built, each input below either may be
/// answered from it (the controls) or must take today's path; in both cases
/// the answer equals the same request's with the table dropped.
#[tokio::test]
async fn excluded_inputs_count_as_today_and_controls_read_the_table() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, &tmp, INDEX, false).await;
    seed(&state, &tmp, DISTINCT_INDEX, true).await;
    let app = search_router(Arc::clone(&state));
    let facets = json!(["brand", "color"]);
    let base = |extra: Value| {
        let mut body = json!({"query": "", "facets": facets});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    struct Case {
        name: &'static str,
        index: &'static str,
        body: Value,
        key_filter: Option<&'static str>,
        forced: Option<&'static [&'static str]>,
        answered: bool,
    }
    let case = |name, body, answered| Case {
        name,
        index: INDEX,
        body,
        key_filter: None,
        forced: None,
        answered,
    };
    let cases = [
        case("plain", base(json!({})), true),
        case("hitsPerPage 0", base(json!({"hitsPerPage": 0})), true),
        case("page 1", base(json!({"hitsPerPage": 2, "page": 1})), true),
        case(
            "rule with user data only",
            base(json!({"ruleContexts": ["banner"]})),
            true,
        ),
        // Today's code ignores it without distinct (transforms.rs).
        case(
            "facetingAfterDistinct without distinct",
            base(json!({"facetingAfterDistinct": true})),
            true,
        ),
        case("filters", base(json!({"filters": "color:red"})), false),
        case(
            "facetFilters",
            base(json!({"facetFilters": [["color:red"]]})),
            false,
        ),
        case(
            "numericFilters",
            base(json!({"numericFilters": ["price>=30"]})),
            false,
        ),
        case("tagFilters", base(json!({"tagFilters": ["sale"]})), false),
        Case {
            key_filter: Some("color:red"),
            ..case("secured key filter", base(json!({})), false)
        },
        Case {
            forced: Some(&["color:red"]),
            ..case("forced-filters header", base(json!({})), false)
        },
        case(
            "aroundLatLng with radius",
            base(json!({"aroundLatLng": "48.85,2.35", "aroundRadius": 50000})),
            false,
        ),
        case(
            "aroundLatLng, automatic radius",
            base(json!({"aroundLatLng": "48.85,2.35"})),
            false,
        ),
        case(
            "insideBoundingBox",
            base(json!({"insideBoundingBox": [[49.0, 2.0, 48.0, 3.0]]})),
            false,
        ),
        case(
            "insidePolygon",
            base(json!({"insidePolygon": [[49.0, 2.0, 49.0, 3.0, 48.0, 3.0, 48.0, 2.0]]})),
            false,
        ),
        case(
            "optionalFilters",
            base(json!({"optionalFilters": ["color:red"]})),
            false,
        ),
        case(
            "distinct by request",
            base(json!({"distinct": true})),
            false,
        ),
        Case {
            index: DISTINCT_INDEX,
            ..case("distinct by index default", base(json!({})), false)
        },
        case(
            "facetingAfterDistinct with distinct",
            base(json!({"distinct": true, "facetingAfterDistinct": true})),
            false,
        ),
        case(
            "rule that hides",
            base(json!({"ruleContexts": ["hide"]})),
            false,
        ),
        case(
            "rule that filters",
            base(json!({"ruleContexts": ["filter"]})),
            false,
        ),
        case("rule geo", base(json!({"ruleContexts": ["geo"]})), false),
        case(
            "rule that pins",
            base(json!({"ruleContexts": ["pin"]})),
            false,
        ),
        case(
            "rule query rewrite",
            base(json!({"ruleContexts": ["rewrite"]})),
            false,
        ),
        case(
            "filterOnly attribute",
            json!({"query": "", "facets": ["sku"]}),
            false,
        ),
        case(
            "attribute over the value cap",
            json!({"query": "", "facets": ["many"]}),
            false,
        ),
        case(
            "maxValuesPerFacet above 1,000",
            base(json!({"maxValuesPerFacet": 1500})),
            false,
        ),
        case("a query", base(json!({"query": "lamp"})), false),
    ];
    for case in cases {
        state.manager.facet_cache.clear();
        let before = state.manager.facet_table_reads_for_test(case.index);
        let served = call(&app, case.index, &case.body, case.key_filter, case.forced).await;
        let answered = state.manager.facet_table_reads_for_test(case.index) > before;
        assert_eq!(
            answered, case.answered,
            "{}: answered from the table",
            case.name
        );
        state.manager.drop_facet_table_for_test(case.index);
        state.manager.facet_cache.clear();
        let today = call(&app, case.index, &case.body, case.key_filter, case.forced).await;
        state.manager.build_facet_table_now_for_test(case.index, 3);
        assert_eq!(counted(&served), counted(&today), "{}", case.name);
    }
}

/// Truncated tables still return exact counts through the page and cache.
#[tokio::test]
async fn facets_count_flags_follow_the_search() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let index = "facet_real_cap";
    state.manager.create_tenant(index).unwrap();
    save_index_settings(
        &state,
        index,
        &flapjack::index::settings::IndexSettings {
            attributes_for_faceting: vec!["brand".into()],
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            index,
            (0..1002)
                .map(|i| {
                    Document::from_json(
                        &json!({"objectID":format!("c{i}"),"brand":format!("brand-{i:04}")}),
                    )
                    .unwrap()
                })
                .collect(),
        )
        .await
        .unwrap();
    assert!(state.manager.wait_for_facet_table_for_test(index));
    let app = search_router(Arc::clone(&state));
    for limit in [0, 20] {
        state.manager.facet_cache.clear();
        let body =
            json!({"query":"","facets":["brand"],"maxValuesPerFacet":1000,"hitsPerPage":limit});
        let before = state.manager.facet_table_reads_for_test(index);
        let served = call(&app, index, &body, None, None).await;
        assert!(
            state.manager.facet_table_reads_for_test(index) > before,
            "a real prepared table must answer"
        );
        assert_eq!(served["facets"]["brand"].as_object().unwrap().len(), 1000);
        assert_eq!(served["exhaustive"]["facetValues"], false);
        assert_eq!(served["exhaustive"]["facetsCount"], true);
        assert_eq!(served["exhaustiveFacetsCount"], true);
        let cached = call(&app, index, &body, None, None).await;
        assert_eq!(counted(&served), counted(&cached));
        assert_eq!(cached["exhaustive"]["facetValues"], false);
        assert_eq!(cached["exhaustive"]["facetsCount"], true);
        assert_eq!(cached["exhaustiveFacetsCount"], true);
    }
}

#[tokio::test]
async fn signed_key_parent_and_child_filters_bypass_the_full_index_table() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp)
        .with_analytics()
        .build_shared();
    seed(&state, &tmp, INDEX, false).await;
    let store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "facet-table-test-admin",
    ));
    let mut parent = store
        .list_all()
        .into_iter()
        .find(|key| key.description == "Default Search API Key")
        .unwrap();
    parent.query_parameters = "filters=brand%3AAcme".into();
    parent.indexes = vec![INDEX.into()];
    let (_, plain) = store.create_key(parent);
    let signed =
        crate::auth::generate_secured_api_key(&plain, "filters=color%3Ared&validUntil=9999999999");
    let app = crate::test_helpers::build_test_router_for_state(
        Arc::clone(&state),
        &tmp,
        Some(store),
        tmp.path(),
    );
    let before = state.manager.facet_table_reads_for_test(INDEX);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/1/indexes/{INDEX}/query"))
                .header("content-type", "application/json")
                .header("x-algolia-application-id", "facet-table-test")
                .header("x-algolia-api-key", signed)
                .body(Body::from(
                    json!({"query":"", "facets":["brand","color"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nbHits"], 1);
    assert_eq!(
        body["facets"],
        json!({"brand":{"Acme":1}, "color":{"red":1}})
    );
    let ids: Vec<_> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["a"]);
    assert_eq!(
        state.manager.facet_table_reads_for_test(INDEX),
        before,
        "a signed key must not read full-index counts"
    );
}

#[tokio::test]
async fn custom_ranking_page_and_ranking_info_match_without_the_table() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, &tmp, INDEX, false).await;
    let mut ranked = settings(false);
    ranked.custom_ranking = Some(vec!["desc(price)".into()]);
    save_index_settings(&state, INDEX, &ranked);
    state
        .manager
        .get_or_load(INDEX)
        .unwrap()
        .reload()
        .unwrap()
        .build();
    assert!(state.manager.wait_for_facet_table_for_test(INDEX));
    let app = search_router(Arc::clone(&state));
    let body = json!({"query":"", "facets":["brand"], "hitsPerPage":2, "page":1});
    state.manager.facet_cache.clear();
    let before = state.manager.facet_table_reads_for_test(INDEX);
    let served = call(&app, INDEX, &body, None, None).await;
    assert_eq!(state.manager.facet_table_reads_for_test(INDEX), before + 1);
    let ids: Vec<_> = served["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["d", "c"]);
    let before_calls = state.manager.facet_collection_calls_for_test(INDEX);
    let warm = call(&app, INDEX, &body, None, None).await;
    assert_eq!(counted(&warm), counted(&served));
    assert_eq!(
        state.manager.facet_table_reads_for_test(INDEX),
        before + 1,
        "the warm request must reuse the scoped request-cache entry"
    );
    assert_eq!(
        state.manager.facet_collection_calls_for_test(INDEX),
        before_calls,
        "the warm custom-ranked page must not recount facets"
    );
    state.manager.drop_facet_table_for_test(INDEX);
    state.manager.facet_cache.clear();
    let today = call(&app, INDEX, &body, None, None).await;
    assert_eq!(counted(&served), counted(&today));
}
