use super::*;

async fn assert_mixed_custom_ranking(target: &str) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let primary_settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["tier".into()],
        replicas: Some(vec![
            "numeric-standard".into(),
            "virtual(numeric-virtual)".into(),
        ]),
        custom_ranking: Some(vec!["asc(n)".into()]),
        ..Default::default()
    };
    let replica_settings = flapjack::index::settings::IndexSettings {
        primary: Some("numeric-primary".into()),
        replicas: None,
        ..primary_settings.clone()
    };
    let documents = vec![
        Document::from_json(&json!({"objectID":"integer","tier":0,"n":2})).unwrap(),
        Document::from_json(&json!({"objectID":"float","tier":0,"n":1.5})).unwrap(),
    ];
    for (index, settings) in [
        ("numeric-primary", &primary_settings),
        ("numeric-standard", &replica_settings),
    ] {
        state.manager.create_tenant(index).unwrap();
        save_index_settings(&state, index, settings);
        state
            .manager
            .add_documents_sync(index, documents.clone())
            .await
            .unwrap();
    }
    save_index_settings(&state, "numeric-virtual", &replica_settings);
    let app = search_router(state.clone());
    for custom_ranking in [
        vec!["asc(n)".into()],
        vec!["asc(tier)".into(), "asc(n)".into()],
    ] {
        let mut settings = if target == "numeric-primary" {
            primary_settings.clone()
        } else {
            replica_settings.clone()
        };
        settings.custom_ranking = Some(custom_ranking);
        save_index_settings(&state, target, &settings);
        for facets in [json!([]), json!(["tier"])] {
            let response =
                post_search(&app, target, json!({"query":"","facets":facets}), None).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                hit_ids(&body_json(response).await),
                vec!["float", "integer"],
                "{target}: mixed numeric magnitudes with one or two ranking attributes"
            );
        }
    }
}

#[tokio::test]
async fn numeric_sort_http_primary_mixed_custom_ranking() {
    assert_mixed_custom_ranking("numeric-primary").await;
}
#[tokio::test]
async fn numeric_sort_http_standard_replica_mixed_custom_ranking() {
    assert_mixed_custom_ranking("numeric-standard").await;
}
#[tokio::test]
async fn numeric_sort_http_virtual_replica_mixed_custom_ranking() {
    assert_mixed_custom_ranking("numeric-virtual").await;
}

#[tokio::test]
async fn numeric_sort_http_keeps_optional_filter_precedence() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("numeric-precedence").unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        custom_ranking: Some(vec!["asc(n)".into()]),
        attributes_for_faceting: vec!["bucket".into()],
        ..Default::default()
    };
    save_index_settings(&state, "numeric-precedence", &settings);
    let index = state.manager.get_or_load("numeric-precedence").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    let rows = (0..20)
        .map(|i| (format!("boost{i:02}"), 1000 + i, "boost"))
        .chain((0..130).map(|i| (format!("early{i:03}"), 2000 + i, "regular")))
        .chain((0..250).map(|i| (format!("late{i:03}"), i, "regular")));
    for (id, n, bucket) in rows {
        let document = Document::from_json(&json!({"objectID":id,"n":n,"bucket":bucket})).unwrap();
        writer
            .add_document(
                index
                    .converter()
                    .to_tantivy(&document, Some(&settings))
                    .unwrap(),
            )
            .unwrap();
    }
    writer.commit().unwrap();
    index.reader().reload().unwrap();
    let app = search_router(state);
    for facets in [json!([]), json!(["bucket"])] {
        let response = post_search(
            &app,
            "numeric-precedence",
            json!({"query":"","hitsPerPage":20,
            "optionalFilters":["bucket:boost<score=10>"],"facets":facets}),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            hit_ids(&body_json(response).await),
            (0..20).map(|i| format!("boost{i:02}")).collect::<Vec<_>>(),
            "optional-filter criterion precedes custom ranking"
        );
    }
}
