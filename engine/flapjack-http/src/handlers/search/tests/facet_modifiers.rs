//! `attributesForFaceting` modifiers `filterOnly`, `searchable` and `afterDistinct`
//! in any nesting, as a stock Algolia client declares them (reproduced on 1.0.31).
use super::*;

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route("/1/indexes/:indexName/queries", post(batch_search))
        .route(
            "/1/indexes/:indexName/settings",
            get(crate::handlers::settings::get_settings),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(crate::handlers::facets::search_facet_values),
        )
        .with_state(state)
}

/// Group g1: three Acme records; group g2: one Zen record.
fn brand_records() -> Vec<Value> {
    vec![
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g2", "brand": "Zen"}),
    ]
}

fn lvl_records() -> Vec<Value> {
    vec![
        json!({"categories": {"lvl0": "A", "lvl1": "A > B"}}),
        json!({"categories": {"lvl0": "A", "lvl1": "A > C"}}),
        json!({"categories": {"lvl0": "D", "lvl1": "D > E"}}),
    ]
}

fn settings_with(facets: &[&str]) -> flapjack::index::settings::IndexSettings {
    flapjack::index::settings::IndexSettings {
        attributes_for_faceting: facets.iter().map(|f| f.to_string()).collect(),
        attribute_for_distinct: Some("group".into()),
        ..Default::default()
    }
}

async fn add(state: &Arc<AppState>, index: &str, first_id: usize, records: Vec<Value>) {
    let documents = records
        .into_iter()
        .enumerate()
        .map(|(i, mut record)| {
            record["objectID"] = json!((first_id + i).to_string());
            Document::from_json(&record).unwrap()
        })
        .collect();
    state
        .manager
        .add_documents_sync(index, documents)
        .await
        .unwrap();
}

/// Settings first, then records `1..`: the order a stock client uses.
async fn index_with(index: &str, facets: &[&str], records: Vec<Value>) -> (TempDir, Router) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant(index).unwrap();
    save_index_settings(&state, index, &settings_with(facets));
    add(&state, index, 1, records).await;
    (tmp, router(state))
}

async fn search_body(app: &Router, index: &str, params: Value) -> (StatusCode, Value) {
    let mut body = json!({"query": ""});
    body.as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    let response = post_search(app, index, body, None).await;
    (response.status(), body_json(response).await)
}

async fn facets(app: &Router, index: &str, requested: Value) -> Value {
    let (status, body) = search_body(app, index, json!({"facets": requested})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.get("facets").cloned().unwrap_or(json!({}))
}

async fn nb_hits(app: &Router, index: &str, filters: &str) -> Value {
    let (status, body) =
        search_body(app, index, json!({"filters": filters, "distinct": false})).await;
    assert_eq!(status, StatusCode::OK, "{filters}: {body}");
    body["nbHits"].clone()
}

/// Status and `{value: count}` of a facet-value search.
async fn facet_search(app: &Router, index: &str, facet: &str, query: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/1/indexes/{index}/facets/{facet}/query"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"facetQuery": query}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    let hits = body["facetHits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .map(|hit| {
                    (
                        hit["value"].as_str().unwrap().to_string(),
                        hit["count"].clone(),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        })
        .map(Value::Object)
        .unwrap_or(Value::Null);
    (status, hits)
}

/// Status and `{value: count}` of a multi-query `type: "facet"` request on
/// `/1/indexes/*/queries`, the facet-search path InstantSearch uses.
async fn multi_query_facet_search(
    app: &Router,
    index: &str,
    facet: &str,
    query: &str,
) -> (StatusCode, Value) {
    let response = post_batch_search(
        app,
        json!({"requests": [
            {"indexName": index, "type": "facet", "facet": facet, "facetQuery": query}
        ]}),
    )
    .await;
    let status = response.status();
    let body = body_json(response).await;
    let hits = body["results"][0]["facetHits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .map(|hit| {
                    (
                        hit["value"].as_str().unwrap().to_string(),
                        hit["count"].clone(),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        })
        .map(Value::Object)
        .unwrap_or(Value::Null);
    (status, hits)
}

/// `attributesForFaceting` as `getSettings` returns it.
async fn saved_facets(app: &Router, index: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/1/indexes/{index}/settings"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await["attributesForFaceting"].clone()
}

/// Algolia: "You can combine this modifier with searchable:
/// afterDistinct(searchable(attribute))". Both nestings keep the attribute
/// counted, filterable and facet-searchable, and `getSettings` returns the entry
/// exactly as saved.
#[tokio::test]
async fn nested_after_distinct_and_searchable_keep_faceting_filtering_and_facet_search() {
    for entry in [
        "afterDistinct(searchable(brand))",
        "searchable(afterDistinct(brand))",
    ] {
        let (_tmp, app) = index_with("nested", &[entry], brand_records()).await;
        assert_eq!(
            saved_facets(&app, "nested").await,
            json!([entry]),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "nested", json!(["brand"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "nested", json!(["*"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{entry}"
        );
        assert_eq!(
            nb_hits(&app, "nested", "brand:Acme").await,
            json!(3),
            "{entry}"
        );
        assert_eq!(
            facet_search(&app, "nested", "brand", "Acme").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{entry}"
        );
    }
}

/// `filterOnly(x)`: filterable, never returned or counted as a facet, never
/// facet-searchable (filter-only wins over searchable).
#[tokio::test]
async fn filter_only_filters_but_is_never_a_facet() {
    for entry in [
        "filterOnly(brand)",
        "filterOnly(searchable(brand))",
        "searchable(filterOnly(brand))",
    ] {
        let (_tmp, app) = index_with("fo", &[entry, "group"], brand_records()).await;
        assert_eq!(
            saved_facets(&app, "fo").await,
            json!([entry, "group"]),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "fo", json!(["brand"])).await,
            json!({}),
            "{entry}"
        );
        let star = facets(&app, "fo", json!(["*"])).await;
        assert!(
            star.get("brand").is_none() && star.get("group").is_some(),
            "{entry}: {star}"
        );
        assert_eq!(nb_hits(&app, "fo", "brand:Acme").await, json!(3), "{entry}");
        let (status, _) = facet_search(&app, "fo", "brand", "Acme").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{entry}");
    }
}

/// The multi-query `type: "facet"` gate reads modifiers through the same parser:
/// a nested `searchable` is facet-searchable there, and a filter-only entry
/// answers 200 with no facet hits (this path never answers 400).
#[tokio::test]
async fn multi_query_facet_search_reads_nested_and_filter_only_modifiers() {
    for entry in [
        "afterDistinct(searchable(brand))",
        "searchable(afterDistinct(brand))",
    ] {
        let (_tmp, app) = index_with("mq", &[entry], brand_records()).await;
        assert_eq!(
            multi_query_facet_search(&app, "mq", "brand", "Ac").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{entry}"
        );
    }
    for entry in ["filterOnly(brand)", "filterOnly(searchable(brand))"] {
        let (_tmp, app) = index_with("mq", &[entry], brand_records()).await;
        assert_eq!(
            multi_query_facet_search(&app, "mq", "brand", "Ac").await,
            (StatusCode::OK, json!({})),
            "{entry}"
        );
    }
}

/// Modifiers apply per entry, not per name: a `filterOnly` entry does not hide
/// a name that another entry declares countable or searchable.
#[tokio::test]
async fn filter_only_in_one_entry_does_not_hide_the_name_another_entry_declares() {
    for facets_list in [
        ["filterOnly(brand)", "searchable(brand)"],
        ["searchable(brand)", "filterOnly(brand)"],
    ] {
        let (_tmp, app) = index_with("mixed", &facets_list, brand_records()).await;
        let label = format!("{facets_list:?}");
        assert_eq!(
            facets(&app, "mixed", json!(["brand"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{label}"
        );
        assert_eq!(
            facets(&app, "mixed", json!(["*"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{label}"
        );
        assert_eq!(
            facet_search(&app, "mixed", "brand", "Ac").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{label}"
        );
        assert_eq!(
            nb_hits(&app, "mixed", "brand:Acme").await,
            json!(3),
            "{label}"
        );
    }
    // A filter-only parent does not hide a child declared on its own.
    let (_tmp, app) = index_with(
        "parent",
        &["filterOnly(categories)", "categories.lvl0"],
        lvl_records(),
    )
    .await;
    assert_eq!(
        facets(&app, "parent", json!(["categories.lvl0"])).await,
        json!({"categories.lvl0": {"A": 2, "D": 1}})
    );
}

/// `afterDistinct` is parsed and changes no count: it answers like the plain name.
#[tokio::test]
async fn after_distinct_alone_counts_like_the_plain_name() {
    let (_tmp, plain) = index_with("plain", &["brand"], brand_records()).await;
    let (_tmp2, after) = index_with("after", &["afterDistinct(brand)"], brand_records()).await;
    for request in [
        json!({"facets": ["brand"]}),
        json!({"facets": ["brand"], "distinct": true}),
    ] {
        let (_, p) = search_body(&plain, "plain", request.clone()).await;
        let (_, a) = search_body(&after, "after", request.clone()).await;
        assert_eq!(p["facets"], a["facets"], "{request}");
        assert_eq!(p["nbHits"], a["nbHits"], "{request}");
    }
}

/// Malformed and unknown entries answer as they always have: without its
/// closing `)`, `searchable(brand` is the searchable name `brand`; an unknown
/// wrapper stays part of the name, so `unknown(brand)` declares no `brand`.
#[tokio::test]
async fn malformed_and_unknown_modifiers_answer_as_before() {
    let (_tmp, app) = index_with("open", &["searchable(brand"], brand_records()).await;
    assert_eq!(
        saved_facets(&app, "open").await,
        json!(["searchable(brand"])
    );
    assert_eq!(
        facets(&app, "open", json!(["brand"])).await,
        json!({"brand": {"Acme": 3, "Zen": 1}})
    );
    assert_eq!(
        facet_search(&app, "open", "brand", "Ac").await,
        (StatusCode::OK, json!({"Acme": 3}))
    );

    let (_tmp2, app) = index_with("unknown", &["unknown(brand)"], brand_records()).await;
    assert_eq!(
        saved_facets(&app, "unknown").await,
        json!(["unknown(brand)"])
    );
    assert_eq!(facets(&app, "unknown", json!(["brand"])).await, json!({}));
    assert_eq!(nb_hits(&app, "unknown", "brand:Acme").await, json!(0));
    let (status, _) = facet_search(&app, "unknown", "brand", "Ac").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The `lvl` paths under a declared parent are already stored, so with only
/// `searchable(categories)` declared its `lvl` children count and facet-search.
#[tokio::test]
async fn a_declared_parent_counts_and_facet_searches_its_lvl_children() {
    let (_tmp, app) = index_with("lvl", &["searchable(categories)"], lvl_records()).await;
    assert_eq!(
        facets(&app, "lvl", json!(["categories.lvl0", "categories.lvl1"])).await,
        json!({
            "categories.lvl0": {"A": 2, "D": 1},
            "categories.lvl1": {"A > B": 1, "A > C": 1, "D > E": 1}
        })
    );
    assert_eq!(
        facet_search(&app, "lvl", "categories.lvl0", "A").await,
        (StatusCode::OK, json!({"A": 2}))
    );
}

/// Named limit: an index that already holds `afterDistinct(searchable(x))` has
/// no stored facet path for `x` in records written before this change (the old
/// reading was the name `searchable(x`), so `x` counts only records written
/// after, until the one-time rewrite. Filters read the whole record and are
/// right at once.
#[tokio::test]
async fn records_written_before_the_parser_change_are_not_counted_until_rewritten() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("old").unwrap();
    // Records written while `brand` stored no path: the same as under the old
    // reading of the entry.
    save_index_settings(&state, "old", &settings_with(&["group"]));
    add(&state, "old", 1, brand_records()).await;
    save_index_settings(
        &state,
        "old",
        &settings_with(&["afterDistinct(searchable(brand))"]),
    );
    add(
        &state,
        "old",
        5,
        vec![json!({"group": "g3", "brand": "Acme"})],
    )
    .await;
    let app = router(state);
    assert_eq!(
        facets(&app, "old", json!(["brand"])).await,
        json!({"brand": {"Acme": 1}})
    );
    assert_eq!(nb_hits(&app, "old", "brand:Acme").await, json!(4));
}
