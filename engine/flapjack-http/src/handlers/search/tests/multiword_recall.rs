use super::*;

#[tokio::test]
async fn typo_tolerant_multiword_keeps_all_exact_matches_across_union_windows() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "multiword-recall";
    state.manager.create_tenant(name).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        custom_ranking: Some(vec!["desc(sequence)".into()]),
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    let mut expected = Vec::new();
    // Several 4096-document union horizons in one deterministic segment.
    for position in 0..16000 {
        // At the next union horizon, "cobalt" matches but "anchor" does not.
        // Seeking past this row must retain the following buffered matches.
        let i = match position {
            4096 => 4014,
            4014 => 4096,
            other => other,
        };
        let n = (i + 52000) % 4001;
        let title = if n < 31 { "anchorage" } else { "anchor" };
        let description = if n % 3 == 0 { "cobalt nebula" } else { "quiet" };
        let id = format!("r{i:05}");
        if title == "anchor" && description == "cobalt nebula" {
            expected.push(id.clone());
        }
        let document = Document::from_json(&json!({
            "objectID":id, "title":title, "description":description, "sequence":i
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
    drop(writer);
    index.reader().reload().unwrap();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    let reference: Value =
        serde_json::from_str(include_str!("algolia_multiword_recall_reference.json")).unwrap();
    assert_eq!(
        expected.len(),
        reference["expectedCount"].as_u64().unwrap() as usize
    );
    let app = search_router(state);
    for query_type in ["prefixNone", "prefixLast"] {
        for typo_tolerance in [false, true] {
            let body = body_json(
                post_search(
                    &app,
                    name,
                    json!({
                        "query":"anchor cobalt", "queryType":query_type,
                        "typoTolerance":typo_tolerance, "hitsPerPage":20,
                        "attributesToHighlight":[]
                    }),
                    None,
                )
                .await,
            )
            .await;
            assert_eq!(
                body["nbHits"],
                expected.len(),
                "{query_type}, typos={typo_tolerance}"
            );
            assert_eq!(
                hit_ids(&body),
                serde_json::from_value::<Vec<String>>(reference["expectedIds"].clone()).unwrap(),
                "{query_type}, typos={typo_tolerance}"
            );
        }
    }
}
