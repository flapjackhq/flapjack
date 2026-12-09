use super::*;
use flapjack::index::settings::IndexSettings;

#[tokio::test]
async fn http_empty_facet_reads_table_without_collecting_records() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "facet-table-http-count";
    state.manager.create_tenant(name).unwrap();
    let settings = IndexSettings {
        attributes_for_faceting: vec!["brand".into()],
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    for segment in 0..3 {
        for n in 0..2 {
            let doc = Document::from_json(&serde_json::json!({
                "objectID": format!("s{segment}-{n}"), "brand": if n == 0 { "Acme" } else { "Ikea" }
            }))
            .unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
    }
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    assert!(state.manager.wait_for_facet_table_for_test(name));
    let app = search_router(Arc::clone(&state));
    for limit in [20, 0] {
        let request = || {
            Request::builder()
                .method(Method::POST)
                .uri(format!("/1/indexes/{name}/query"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"query":"", "facets":["brand"], "hitsPerPage":limit})
                        .to_string(),
                ))
                .unwrap()
        };
        // #390 re-enabled the request cache after the design was written.
        // The prepared table must also answer cold requests/after eviction,
        // independently of that short-lived cache.
        state.manager.facet_cache.clear();
        let first = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first = body_json(first).await;
        assert_eq!(first["nbHits"], 6);
        assert_eq!(
            first["facets"]["brand"],
            serde_json::json!({"Acme":3,"Ikea":3})
        );
        state.manager.facet_cache.clear();
        let before = state.manager.facet_collection_calls_for_test(name);
        let second = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let second = body_json(second).await;
        assert_eq!(second["facets"], first["facets"]);
        assert_eq!(second["nbHits"], first["nbHits"]);
        assert_eq!(second["exhaustive"]["facetsCount"], true);
        assert_eq!(
            state.manager.facet_collection_calls_for_test(name) - before,
            0,
            "the repeated HTTP query recounted live records at limit {limit}"
        );
    }
}
