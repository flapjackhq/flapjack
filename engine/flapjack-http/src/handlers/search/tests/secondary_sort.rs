use super::*;

fn seed(state: &Arc<AppState>, count: usize) {
    state.manager.create_tenant("secondary").unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attributes_for_faceting: vec!["group".into()],
        ..Default::default()
    };
    save_index_settings(state, "secondary", &settings);
    let index = state.manager.get_or_load("secondary").unwrap();
    // Equal primary values and extremes deliberately outside any preliminary window.
    let ids: Vec<_> = if count > 1000 {
        (20..count - 20)
            .rev()
            .chain(0..20)
            .chain(count - 20..count)
            .collect()
    } else {
        (0..count).collect()
    };
    for chunk in ids.chunks(667) {
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        for &i in chunk {
            let group = if i % 2 == 0 { json!(0) } else { json!(0.0) };
            let document = Document::from_json(&json!({
                "objectID":i.to_string(), "title":"anchor", "group":group,
                "rank": i % 31, "position":i
            }))
            .unwrap();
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
    }
    index.reader().reload().unwrap();
}

fn expected(count: usize, offset: usize, rank_desc: bool, position_desc: bool) -> Vec<String> {
    let mut ids: Vec<_> = (0..count).collect();
    ids.sort_by(|a, b| {
        let rank = (a % 31).cmp(&(b % 31));
        let position = a.cmp(b);
        (if rank_desc { rank.reverse() } else { rank }).then(if position_desc {
            position.reverse()
        } else {
            position
        })
    });
    ids.into_iter()
        .skip(offset)
        .take(20)
        .map(|i| i.to_string())
        .collect()
}

#[tokio::test]
async fn secondary_sort_minimal_two_records_reverse_secondary_direction() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, 2);
    let app = search_router(state);
    for (order, ids) in [("asc", vec!["0", "1"]), ("desc", vec!["1", "0"])] {
        let response = post_search(
            &app,
            "secondary",
            json!({"sort":["group:asc",format!("position:{order}")]}),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(hit_ids(&body), ids);
        let params: HashMap<_, _> =
            url::form_urlencoded::parse(body["params"].as_str().unwrap().as_bytes())
                .into_owned()
                .collect();
        assert_eq!(params["sort"], format!("group:asc,position:{order}"));
    }
}

#[tokio::test]
async fn secondary_sort_global_http_pages_facets_and_text() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, 4001);
    let app = search_router(state);
    for rank_desc in [false, true] {
        for position_desc in [false, true] {
            for offset in [0, 37] {
                for (query, facets) in [("", json!([])), ("anchor", json!(["group"]))] {
                    let sort = vec![
                        "group:asc".to_string(),
                        format!("rank:{}", if rank_desc { "desc" } else { "asc" }),
                        format!("position:{}", if position_desc { "desc" } else { "asc" }),
                    ];
                    let response = post_search(&app,"secondary",json!({"query":query,"facets":facets,"sort":sort,"offset":offset,"length":20}),None).await;
                    assert_eq!(response.status(), StatusCode::OK);
                    let body = body_json(response).await;
                    assert_eq!(body["nbHits"], 4001);
                    assert_eq!(
                        hit_ids(&body),
                        expected(4001, offset, rank_desc, position_desc)
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn secondary_sort_get_and_encoded_params_preserve_all_clauses() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, 4001);
    let app = search_router(state);
    for raw_sort in [
        "group:asc,rank:asc,position:desc",
        r#"["group:asc","rank:asc","position:desc"]"#,
    ] {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("sort", raw_sort)
            .append_pair("offset", "37")
            .append_pair("length", "20")
            .finish();
        for response in [
            get_search(&app, &format!("/1/indexes/secondary?{params}")).await,
            post_search(&app, "secondary", json!({"params":params}), None).await,
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                hit_ids(&body_json(response).await),
                expected(4001, 37, false, true)
            );
        }
    }
}

#[tokio::test]
async fn secondary_sort_multi_search_orders_each_request_independently() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, 4001);
    let app = batch_router(state);
    let response = post_batch_search(&app,json!({"requests":[
        {"indexName":"secondary","sort":["group:asc","rank:asc","position:desc"],"offset":37,"length":20},
        {"indexName":"secondary","sort":["group:desc","rank:desc","position:asc"],"hitsPerPage":20}
    ]})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        hit_ids(&body["results"][0]),
        expected(4001, 37, false, true)
    );
    assert_eq!(hit_ids(&body["results"][1]), expected(4001, 0, true, false));
}

#[tokio::test]
async fn secondary_sort_rejects_invalid_later_clauses() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, 2);
    let app = search_router(state);
    for bad in ["rank:sideways", "rank", ":asc"] {
        let response =
            post_search(&app, "secondary", json!({"sort":["group:asc",bad]}), None).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["message"],
            format!("Invalid sort specification: {bad}. Expected field:asc or field:desc")
        );
    }
}
