use super::*;
use flapjack::index::settings::IndexSettings;

async fn search_replica_pair(
    app: &Router,
    indexes: [&str; 2],
    query: Value,
    multi: bool,
) -> Vec<Value> {
    if !multi {
        let mut results = Vec::new();
        for index in indexes {
            let response = post_search(app, index, query.clone(), None).await;
            assert_eq!(response.status(), StatusCode::OK);
            results.push(body_json(response).await);
        }
        return results;
    }
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in query.as_object().unwrap() {
        let value = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        params.append_pair(key, &value);
    }
    let params = params.finish();
    let response = post_batch_search(
        app,
        json!({"requests":[
            {"indexName":indexes[0],"params":params},
            {"indexName":indexes[1],"params":params}
        ]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await["results"]
        .as_array()
        .unwrap()
        .clone()
}

async fn check_view_matches_standard(multi: bool) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let primary = "parity-primary";
    let physical = "parity-standard";
    let view = "parity-view";
    let base = IndexSettings {
        attributes_for_faceting: vec!["category".into()],
        replicas: Some(vec![physical.into(), view.into()]),
        ..Default::default()
    };
    let documents: Vec<_> = (0..96)
        .map(|i| {
            Document::from_json(&json!({
                "objectID": format!("item-{i:03}"), "title":"product",
                "price": i % 7, "quality": i,
                "category": if i % 3 == 0 { "keep" } else { "other" }
            }))
            .unwrap()
        })
        .collect();
    for index in [primary, physical] {
        state.manager.create_tenant(index).unwrap();
        save_index_settings(&state, index, &base);
        state
            .manager
            .add_documents_sync(index, documents.clone())
            .await
            .unwrap();
    }
    let app = if multi {
        batch_router(state.clone())
    } else {
        search_router(state.clone())
    };
    for explicit_sort in [true, false] {
        let mut ranking: Vec<String> = [
            "typo",
            "geo",
            "words",
            "filters",
            "proximity",
            "attribute",
            "exact",
            "custom",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if explicit_sort {
            ranking.insert(0, "desc(price)".into());
        }
        let settings = IndexSettings {
            primary: Some(primary.into()),
            replicas: None,
            ranking: Some(ranking),
            custom_ranking: Some(if explicit_sort {
                vec!["asc(quality)".into()]
            } else {
                vec!["desc(price)".into(), "asc(quality)".into()]
            }),
            ..base.clone()
        };
        for index in [physical, view] {
            save_index_settings(&state, index, &settings);
        }
        assert!(state
            .manager
            .base_path
            .join(physical)
            .join("meta.json")
            .exists());
        assert!(!state
            .manager
            .base_path
            .join(view)
            .join("meta.json")
            .exists());
        assert!(
            !crate::handlers::replicas::is_registered_virtual_replica(&state.manager, view)
                .unwrap()
        );
        for filtered in [false, true] {
            let mut expected: Vec<_> = (0..96).filter(|i| !filtered || i % 3 == 0).collect();
            expected.sort_by_key(|i| (std::cmp::Reverse(i % 7), *i));
            let expected: Vec<_> = expected
                .into_iter()
                .map(|i| format!("item-{i:03}"))
                .collect();
            let mut collected = Vec::new();
            for page in 0..=expected.len().div_ceil(7) {
                let mut query =
                    json!({"query":"", "page":page, "hitsPerPage":7, "facets":["category"]});
                if filtered {
                    query["facetFilters"] = json!(["category:keep"]);
                }
                let results = search_replica_pair(&app, [physical, view], query, multi).await;
                let start = (page * 7).min(expected.len());
                let end = (start + 7).min(expected.len());
                for result in &results {
                    assert_eq!(result["nbHits"], expected.len());
                    assert_eq!(hit_ids(result), expected[start..end]);
                }
                assert_eq!(results[0]["hits"], results[1]["hits"]);
                assert_eq!(results[0]["facets"], results[1]["facets"]);
                collected.extend(hit_ids(&results[1]));
            }
            assert_eq!(collected, expected);
        }
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn ha_parity_e1_view_matches_standard_query() {
    check_view_matches_standard(false).await;
}

#[tokio::test]
async fn ha_parity_e1_view_matches_standard_multi_query() {
    check_view_matches_standard(true).await;
}
