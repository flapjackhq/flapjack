//! `filters` strings on nested attribute names and unquoted values with `-` or `.`,
//! as a stock Algolia client sends them (reproduced on the published 1.0.31).
use super::*;

/// One index per call: `attributes_for_faceting`, then records `1`, `2`, `3`, ...
async fn index_with(name: &str, facets: &[&str], records: Vec<Value>) -> (TempDir, Router) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant(name).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: facets.iter().map(|f| f.to_string()).collect(),
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    let documents = records
        .into_iter()
        .enumerate()
        .map(|(i, mut record)| {
            record["objectID"] = json!((i + 1).to_string());
            Document::from_json(&record).unwrap()
        })
        .collect();
    state
        .manager
        .add_documents_sync(name, documents)
        .await
        .unwrap();
    (tmp, search_router(state))
}

/// Status and sorted hit ids of one search.
async fn ids(app: &Router, index: &str, params: Value) -> (StatusCode, String) {
    let mut body = json!({"query": ""});
    body.as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    let response = post_search(app, index, body, None).await;
    let status = response.status();
    let mut hits = hit_ids(&body_json(response).await);
    hits.sort();
    (status, hits.join(","))
}

async fn assert_ids(app: &Router, index: &str, params: Value, expected: &str) {
    let got = ids(app, index, params.clone()).await;
    assert_eq!(got, (StatusCode::OK, expected.to_string()), "{params}");
}

async fn assert_400(app: &Router, index: &str, params: Value) {
    let (status, _) = ids(app, index, params.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{params}");
}

/// Records 1 and 2 share every probed value; record 3 differs.
fn nested_records() -> Vec<Value> {
    vec![
        json!({
            "author": {"name": "Ann", "age": 30},
            "authors": [{"name": "Ann", "age": 30}, {"name": "Bob", "age": 50}],
            "a": {"b": {"c": "v", "n": 1}},
            "categories": {"lvl0": "A", "lvl1": "A > B"},
            "cats": {"lvl0": "A", "lvl1": ["A > B", "A > C"]},
            "price": {"gross": 1.5},
            "prices": [{"warehouse": "north", "amount": 100000}],
            "north-west": "x",
            "catégorie": "x",
            "not": {"x": "y"},
            "not-x": "y"
        }),
        json!({
            "author": {"name": "Ann", "age": 30},
            "authors": [{"name": "Ann", "age": 30}],
            "a": {"b": {"c": "v", "n": 1}},
            "categories": {"lvl0": "A", "lvl1": "A > C"},
            "cats": {"lvl0": "A", "lvl1": "A > B"},
            "price": {"gross": 1.5},
            // Algolia matches an array of objects as one value set, across elements.
            "prices": [{"warehouse": "north", "amount": 5}, {"warehouse": "south", "amount": 100000}],
            "north-west": "x",
            "catégorie": "x",
            "not": {"x": "y"},
            "not-x": "y"
        }),
        json!({
            "author": {"name": "Bob", "age": 40},
            "authors": [{"name": "Cy", "age": 40}],
            "a": {"b": {"c": "w", "n": 2}},
            "categories": {"lvl0": "D", "lvl1": "D > E"},
            "cats": {"lvl0": "D", "lvl1": "D > E"},
            "price": {"gross": 3.0},
            "prices": [{"warehouse": "south", "amount": 5}],
            "north-west": "z",
            "catégorie": "z",
            "not": {"x": "n"},
            "not-x": "n"
        }),
    ]
}

#[tokio::test]
async fn filters_on_declared_nested_names_match_like_facet_filters() {
    let (_tmp, app) = index_with(
        "nested",
        &[
            "author.name",
            "author.age",
            "authors.name",
            "a.b.c",
            "categories.lvl0",
            "categories.lvl1",
            "cats.lvl0",
            "cats.lvl1",
            "prices.warehouse",
            "north-west",
            "catégorie",
            "not.x",
            "not-x",
        ],
        nested_records(),
    )
    .await;
    for filter in [
        // The seven reproduced shapes that answered 400 (object, array of objects,
        // two deep, `lvl`, `lvl` level given as an array).
        "author.name:Ann",
        r#"author.name:"Ann""#,
        "authors.name:Ann",
        "a.b.c:v",
        "categories.lvl0:A",
        r#"cats.lvl1:"A > B""#,
        // Numeric comparisons on nested names.
        "author.age=30",
        "author.age<35",
        "price.gross < 2.0",
        "a.b.n:1 TO 1",
        r#"prices.warehouse:"north" AND prices.amount=100000"#,
        // Names with `-`, letters beyond ASCII, and names starting with `not.`/`not-`.
        "north-west:x",
        "catégorie:x",
        "not.x:y",
        "not-x:y",
        "(author.name:Ann OR author.name:Nobody) AND NOT a.b.c:w",
    ] {
        assert_ids(&app, "nested", json!({ "filters": filter }), "1,2").await;
    }
    // The facetFilters form of the same name already worked; it is the yardstick.
    assert_ids(
        &app,
        "nested",
        json!({"facetFilters": ["author.name:Ann"]}),
        "1,2",
    )
    .await;
    // An empty name part under a declared name is refused by the field-path check.
    assert_400(&app, "nested", json!({"filters": "a.b.c..d:v"})).await;
    // One that no declared name covers matches nothing, like any undeclared name.
    assert_ids(&app, "nested", json!({"filters": "author..name:Ann"}), "").await;
}

/// Algolia: declaring a parent object covers every nested attribute below it.
#[tokio::test]
async fn a_declared_parent_covers_its_children_in_filters_and_facet_filters() {
    let (_tmp, app) = index_with("parent", &["author", "categories"], nested_records()).await;
    for params in [
        json!({"filters": "author.name:Ann"}),
        json!({"filters": "categories.lvl0:A"}),
        json!({"facetFilters": ["author.name:Ann"]}),
        json!({"facetFilters": ["categories.lvl0:A"]}),
    ] {
        assert_ids(&app, "parent", params, "1,2").await;
    }
    // A name that only shares a prefix is not a child.
    assert_ids(&app, "parent", json!({"filters": "authors.name:Ann"}), "").await;
}

/// Algolia quotes a value only for spaces, keywords and quote characters; its own
/// example is `_tags:non-fiction`.
#[tokio::test]
async fn unquoted_values_with_dashes_and_dots_match() {
    let records = vec![
        json!({"_tags": ["non-fiction"], "category": "mens-shoes", "sku": "AB-123", "rating": 4.5, "date": "2024-01-01"}),
        json!({"_tags": ["non-fiction", "x"], "category": "mens-shoes", "sku": "AB-123", "rating": 4.5, "date": "2024-01-01"}),
        json!({"_tags": ["fiction"], "category": "womens-shoes", "sku": "AB-124", "rating": 4.0, "date": "2024-01-02"}),
    ];
    let (_tmp, app) = index_with(
        "values",
        &["_tags", "category", "sku", "rating", "date", "brand"],
        records,
    )
    .await;
    for filter in [
        "_tags:non-fiction",
        "category:mens-shoes",
        "sku:AB-123",
        "rating:4.5",
        "date:2024-01-01",
        "(category:mens-shoes) AND NOT sku:AB-124",
    ] {
        assert_ids(&app, "values", json!({ "filters": filter }), "1,2").await;
    }
}

/// Algolia: "`_tags` and `objectID` are always available" for filtering.
#[tokio::test]
async fn object_id_and_tags_filter_without_being_declared() {
    let records = vec![
        json!({"_tags": ["x"], "brand": "Acme"}),
        json!({"_tags": ["x", "y"], "brand": "Acme"}),
        json!({"_tags": ["y"], "brand": "Zen"}),
    ];
    let (_tmp, app) = index_with("always", &["brand"], records).await;
    assert_ids(&app, "always", json!({"filters": "objectID:1"}), "1").await;
    assert_ids(&app, "always", json!({"filters": "NOT objectID:1"}), "2,3").await;
    assert_ids(&app, "always", json!({"filters": "_tags:x"}), "1,2").await;
    assert_ids(&app, "always", json!({"tagFilters": ["x"]}), "1,2").await;
}

/// Answers that must not move, and the named limits pinned at today's answer.
#[tokio::test]
async fn unchanged_answers_and_named_limits() {
    let records = vec![
        json!({"brand": "Nike", "price": 10, "color": "red"}),
        json!({"brand": "Nike", "price": 20, "color": "blue"}),
        json!({"brand": "Puma", "price": 30, "color": "red"}),
    ];
    let (_tmp, app) = index_with("limits", &["brand"], records).await;
    // Names are case-sensitive.
    assert_ids(&app, "limits", json!({"filters": "Brand:Nike"}), "").await;
    // A leading `-` is not negation in `filters`.
    assert_400(&app, "limits", json!({"filters": "-brand:Nike"})).await;
    assert_400(&app, "limits", json!({"filters": "brand:Nike:x"})).await;
    // Limit: `NOT` before a numeric comparison.
    assert_400(&app, "limits", json!({"filters": "NOT price>10"})).await;
    // Limit: quoted attribute names.
    assert_400(&app, "limits", json!({"filters": r#""brand":Nike"#})).await;
    // Limit: an undeclared name inside OR or NOT empties the whole filter.
    assert_ids(
        &app,
        "limits",
        json!({"filters": "brand:Nike OR color:red"}),
        "",
    )
    .await;
    assert_ids(&app, "limits", json!({"filters": "NOT color:red"}), "").await;
}
