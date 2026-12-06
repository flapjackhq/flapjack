//! `distinct: true` with `attributeForDistinct` over the reproduction index
//! of 60 groups x 3 records: `nbHits` is the number of groups of the whole
//! match set and pages are pages of groups, each group once.
use super::*;

const GROUPS: usize = 60;

/// Member 2 of every group is its best record in every order used here:
/// highest `rank`, and highest objectID for the default empty-query order.
/// `rank` also orders the groups, so group 59 comes first under `desc(rank)`.
fn reproduction_records() -> Vec<Document> {
    (0..GROUPS)
        .flat_map(|group| {
            (0..3).map(move |member| {
                Document::from_json(&json!({
                    "objectID": format!("p{group:02}-{member}"),
                    "title": "item",
                    "product_id": format!("g{group:02}"),
                    "brand": format!("brand{group:02}"),
                    "rank": group * 3 + member,
                }))
                .unwrap()
            })
        })
        .collect()
}

fn reproduction_settings() -> flapjack::index::settings::IndexSettings {
    flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".to_string()]),
        attributes_for_faceting: vec!["filterOnly(brand)".to_string()],
        attribute_for_distinct: Some("product_id".to_string()),
        distinct: Some(flapjack::index::settings::DistinctValue::Bool(true)),
        ..Default::default()
    }
}

async fn reproduction_app(
    tmp: &TempDir,
    settings: flapjack::index::settings::IndexSettings,
) -> (Arc<AppState>, Router) {
    let state = make_basic_search_state(tmp);
    state.manager.create_tenant("repro").unwrap();
    save_index_settings(&state, "repro", &settings);
    state
        .manager
        .add_documents_sync("repro", reproduction_records())
        .await
        .unwrap();
    let app = Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route(
            "/1/indexes/:indexName/browse",
            post(crate::handlers::browse::browse_index),
        )
        .with_state(Arc::clone(&state));
    (state, app)
}

async fn query(app: &Router, body: Value) -> Value {
    let response = post_search(app, "repro", body.clone(), None).await;
    assert_eq!(response.status(), StatusCode::OK, "{body}");
    body_json(response).await
}

fn ids(body: &Value) -> Vec<String> {
    body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap().to_string())
        .collect()
}

/// The default empty-query order (the field-sort collector) and a one-word
/// query (the column ranker); custom ranking and a sorted replica are index
/// settings, set by the tests that need them.
fn orders() -> [Value; 2] {
    [json!({"query": ""}), json!({"query": "item"})]
}

#[tokio::test]
async fn nb_hits_is_60_at_every_page_size() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    for base in orders() {
        for hits_per_page in [0usize, 1, 5, 10, 20, 50, 100, 200, 1000] {
            let mut request = base.clone();
            request["hitsPerPage"] = json!(hits_per_page);
            let body = query(&app, request.clone()).await;
            assert_eq!(body["nbHits"], GROUPS, "{request}");
            let pages = if hits_per_page == 0 {
                0
            } else {
                GROUPS.div_ceil(hits_per_page)
            };
            assert_eq!(body["nbPages"], pages, "{request}");
            assert_eq!(body["exhaustiveNbHits"], true, "{request}");
            assert_eq!(body["exhaustive"]["nbHits"], true, "{request}");
        }
    }
}

#[tokio::test]
async fn pages_of_20_give_20_20_20_then_empty_each_group_once_every_hit_the_2_record() {
    let custom = flapjack::index::settings::IndexSettings {
        custom_ranking: Some(vec!["desc(rank)".to_string()]),
        ..reproduction_settings()
    };
    let sorted = flapjack::index::settings::IndexSettings {
        ranking: Some(vec![
            "desc(rank)".to_string(),
            "typo".to_string(),
            "words".to_string(),
            "proximity".to_string(),
            "attribute".to_string(),
            "exact".to_string(),
            "custom".to_string(),
        ]),
        ..reproduction_settings()
    };
    for (name, settings) in [
        ("plain", reproduction_settings()),
        ("custom ranking", custom),
        ("sorted replica", sorted),
    ] {
        let tmp = TempDir::new().unwrap();
        let (_state, app) = reproduction_app(&tmp, settings).await;
        for base in orders() {
            let mut seen = std::collections::BTreeSet::new();
            for page in 0..4 {
                let mut request = base.clone();
                request["hitsPerPage"] = json!(20);
                request["page"] = json!(page);
                let body = query(&app, request.clone()).await;
                let hits = ids(&body);
                let expected = if page < 3 { 20 } else { 0 };
                assert_eq!(hits.len(), expected, "{name}: {request}: {hits:?}");
                assert_eq!(body["nbHits"], GROUPS, "{name}: {request}");
                assert_eq!(body["nbPages"], 3, "{name}: {request}");
                for id in hits {
                    assert!(id.ends_with("-2"), "{name}: {request}: kept {id}");
                    assert!(seen.insert(id[..3].to_string()), "{name}: {id} twice");
                }
            }
            assert_eq!(seen.len(), GROUPS, "{name}: {base}");
        }
    }
}

#[tokio::test]
async fn offset_55_length_10_gives_5() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    for base in orders() {
        let mut request = base.clone();
        request["offset"] = json!(55);
        request["length"] = json!(10);
        let body = query(&app, request.clone()).await;
        assert_eq!(ids(&body).len(), 5, "{request}");
        assert_eq!(body["nbHits"], GROUPS, "{request}");
    }
}

#[tokio::test]
async fn filter_on_two_brands_reports_2() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    for base in orders() {
        let mut request = base.clone();
        request["filters"] = json!("brand:brand03 OR brand:brand41");
        for hits_per_page in [0, 1, 20] {
            request["hitsPerPage"] = json!(hits_per_page);
            let body = query(&app, request.clone()).await;
            assert_eq!(body["nbHits"], 2, "{request}");
        }
        request["hitsPerPage"] = json!(20);
        let body = query(&app, request.clone()).await;
        let mut hits = ids(&body);
        hits.sort();
        assert_eq!(hits, vec!["p03-2", "p41-2"], "{request}");
    }
}

/// Guard: `distinct: 2` keeps today's answer, records grouped within the
/// retained window of 50 (16 whole groups and 2 records of the 17th).
#[tokio::test]
async fn distinct_2_answers_as_today() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    let body = query(&app, json!({"query": "", "distinct": 2, "hitsPerPage": 20})).await;
    assert_eq!(ids(&body).len(), 20);
    assert_eq!(body["nbHits"], 17);
    assert_eq!(&ids(&body)[..2], ["p59-2", "p59-1"]);
}

/// A request's `distinct: true` means 1 (Algolia: "true | 1"), whatever
/// count the index sets.
#[tokio::test]
async fn request_distinct_true_means_1_over_an_index_distinct_of_2() {
    let tmp = TempDir::new().unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        distinct: Some(flapjack::index::settings::DistinctValue::Integer(2)),
        ..reproduction_settings()
    };
    let (_state, app) = reproduction_app(&tmp, settings).await;
    let body = query(
        &app,
        json!({"query": "", "distinct": true, "hitsPerPage": 20}),
    )
    .await;
    assert_eq!(body["nbHits"], GROUPS);
    let hits = ids(&body);
    assert_eq!(hits.len(), 20);
    assert!(hits.iter().all(|id| id.ends_with("-2")), "{hits:?}");
}

/// Guard: distinct off counts records.
#[tokio::test]
async fn distinct_false_reports_180() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    for base in orders() {
        let mut request = base.clone();
        request["distinct"] = json!(false);
        request["hitsPerPage"] = json!(20);
        let body = query(&app, request.clone()).await;
        assert_eq!(body["nbHits"], 180, "{request}");
        assert_eq!(ids(&body).len(), 20, "{request}");
    }
}

/// Guard: browse ignores distinct.
#[tokio::test]
async fn browse_returns_180() {
    let tmp = TempDir::new().unwrap();
    let (_state, app) = reproduction_app(&tmp, reproduction_settings()).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/repro/browse")
                .header("content-type", "application/json")
                .body(Body::from(json!({"hitsPerPage": 1000}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["nbHits"], 180);
    assert_eq!(body["hits"].as_array().unwrap().len(), 180);
}

/// Guard: a pinned record shows beside its group's kept record, as today.
#[tokio::test]
async fn pinned_record_shows_beside_its_group_as_today() {
    let tmp = TempDir::new().unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        custom_ranking: Some(vec!["desc(rank)".to_string()]),
        ..reproduction_settings()
    };
    let (_state, app) = reproduction_app(&tmp, settings).await;
    let mut rules = flapjack::index::rules::RuleStore::new();
    rules.insert(
        serde_json::from_value(json!({
            "objectID": "pin", "conditions": [{"pattern": "item", "anchoring": "is"}],
            "consequence": {"promote": [{"objectID": "p59-0", "position": 0}]}
        }))
        .unwrap(),
    );
    rules
        .save(&tmp.path().join("repro").join("rules.json"))
        .unwrap();
    let body = query(&app, json!({"query": "item", "hitsPerPage": 20})).await;
    let hits = ids(&body);
    assert_eq!(hits[0], "p59-0", "{hits:?}");
    assert!(hits.contains(&"p59-2".to_string()), "{hits:?}");
}

/// Past the group count's memory cap `nbHits` is an upper bound and both
/// exhaustive fields say so; hits are unaffected.
#[tokio::test]
async fn count_past_the_cap_renders_both_exhaustive_fields_false() {
    let tmp = TempDir::new().unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        attribute_for_distinct: Some("http_capped_key".to_string()),
        ..reproduction_settings()
    };
    let (state, app) = reproduction_app(&tmp, settings).await;
    let records: Vec<Document> = (0..2000)
        .map(|i| {
            Document::from_json(&json!({
                "objectID": format!("z{i:04}"),
                "title": "item",
                "http_capped_key": i % 1000,
            }))
            .unwrap()
        })
        .collect();
    state
        .manager
        .add_documents_sync("repro", records)
        .await
        .unwrap();
    let _cap = state
        .manager
        .cap_distinct_groups_for_test("http_capped_key", 1024);
    for hits_per_page in [0, 20] {
        let body = query(&app, json!({"query": "", "hitsPerPage": hits_per_page})).await;
        assert!(body["nbHits"].as_u64().unwrap() > 1000, "{body}");
        assert_eq!(body["exhaustiveNbHits"], false);
        assert_eq!(body["exhaustive"]["nbHits"], false);
        assert_eq!(ids(&body).len(), hits_per_page);
    }
}
