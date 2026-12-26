use super::*;
use flapjack::index::settings::IndexSettings;

async fn fixture() -> (TempDir, Arc<AppState>, Router) {
    let root = TempDir::new().unwrap();
    let state = make_basic_search_state(&root);
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attributes_for_faceting: vec!["filterOnly(tenant)".into()],
        pagination_limited_to: 25,
        hits_per_page: 10,
        ..Default::default()
    };
    for name in ["window", "window_physical"] {
        state.manager.create_tenant(name).unwrap();
        save_index_settings(&state, name, &settings);
        let docs = (0..75)
            .map(|n| {
                Document::from_json(&json!({
                    "objectID":format!("p{n:03}"),"title":"shoe","price":n,
                    "tenant":if n % 2 == 0 { "even" } else { "odd" }
                }))
                .unwrap()
            })
            .collect();
        state.manager.add_documents_sync(name, docs).await.unwrap();
    }
    save_index_settings(
        &state,
        "window",
        &IndexSettings {
            replicas: Some(vec![
                "window_physical".into(),
                "virtual(window_virtual)".into(),
            ]),
            ..settings.clone()
        },
    );
    for name in ["window_physical", "window_virtual"] {
        save_index_settings(
            &state,
            name,
            &IndexSettings {
                primary: Some("window".into()),
                custom_ranking: Some(vec!["asc(price)".into()]),
                ..settings.clone()
            },
        );
    }
    let app = search_router(state.clone()).merge(batch_router(state.clone()));
    (root, state, app)
}

fn counts(body: &Value, hits: u64, pages: u64) {
    assert_eq!(
        body["nbHits"], hits,
        "nbHits must keep the full matching count: {body}"
    );
    assert_eq!(
        body["nbPages"], pages,
        "wrong pages: expected {pages}, not pages beyond the retrievable window: {body}"
    );
}

#[tokio::test]
async fn stock_search_windows_cap_pages_and_keep_full_hits_on_primary_and_sorted_replicas() {
    let (_root, state, app) = fixture().await;
    for index in ["window", "window_physical", "window_virtual"] {
        for (request, pages, empty) in [
            (json!({"query":"shoe"}), 3, false),
            (json!({"query":"shoe","hitsPerPage":10,"page":0}), 3, false),
            (json!({"query":"shoe","hitsPerPage":10,"page":3}), 3, true),
            (json!({"query":"shoe","hitsPerPage":0}), 0, true),
            (json!({"query":"shoe","offset":0,"length":7}), 4, false),
            (json!({"query":"shoe","offset":25,"length":7}), 4, true),
            (
                json!({"params":"query=shoe&hitsPerPage=10&page=1"}),
                3,
                false,
            ),
        ] {
            let response = post_search(&app, index, request.clone(), None).await;
            assert_eq!(response.status(), StatusCode::OK, "{index}: {request}");
            let body = body_json(response).await;
            counts(&body, 75, pages);
            assert_eq!(body["hits"].as_array().unwrap().is_empty(), empty);
        }
        let response = get_search(
            &app,
            &format!("/1/indexes/{index}?query=shoe&hitsPerPage=10&page=0"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        counts(&body, 75, 3);
        if index != "window" {
            assert_eq!(body["hits"][0]["price"], 0, "must use sorted replica");
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn stock_multi_query_and_rule_filters_cap_each_result_without_truncating_nb_hits() {
    let (_root, state, app) = fixture().await;
    save_rules_json(
        &state,
        "window",
        &json!([{
            "objectID":"even","conditions":[{"context":"even"}],
            "consequence":{"params":{"filters":"tenant:even"}}
        }]),
    );
    let response = post_batch_search(&app, json!({"requests":[
        {"indexName":"window","query":"shoe","hitsPerPage":10},
        {"indexName":"window","params":"query=shoe&hitsPerPage=10&ruleContexts=%5B%22even%22%5D"},
        {"indexName":"window_physical","query":"shoe","hitsPerPage":0},
        {"indexName":"window_virtual","query":"shoe","offset":0,"length":7}
    ]})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    for (result, (hits, pages)) in
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .zip([(75, 3), (38, 3), (75, 0), (75, 4)])
    {
        counts(result, hits, pages);
    }
    assert_eq!(
        body["results"][1]["appliedRules"],
        json!([{"objectID":"even"}])
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn interleaved_search_preserves_its_existing_single_pick_count_and_pages() {
    let root = TempDir::new().unwrap();
    let state = make_search_experiment_state(&root).await;
    for index in ["products_interleave", "products_interleave_variant"] {
        save_index_settings(
            &state,
            index,
            &IndexSettings {
                searchable_attributes: Some(vec!["title".into()]),
                pagination_limited_to: 1,
                ..Default::default()
            },
        );
    }
    let app = search_router(state.clone());
    let response = post_search(
        &app,
        "products_interleave",
        json!({"query":"interleave","hitsPerPage":1}),
        Some("user-a"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["abTestVariantID"], "interleaved");
    // The existing interleave_k is 1 here, so total counts its one drafted pick.
    counts(&body, 1, 1);
    assert_eq!(body["hits"].as_array().unwrap().len(), 1);
    state.manager.graceful_shutdown().await;
}
