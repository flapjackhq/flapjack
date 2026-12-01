use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;

#[tokio::test]
async fn ranking_warm_queries_decode_only_the_retained_window() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
        custom_ranking: Some(vec!["asc(price)".into()]),
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(temp.path().join("ranked/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ranked");
    let index = manager.get_or_load("ranked").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    for i in 0..4001 {
        let price = if i % 2 == 0 {
            json!(4000 - i)
        } else {
            json!((4000 - i) as f64 + 0.25)
        };
        let doc = Document::from_json(
            &json!({"objectID":format!("r{i:04}"),"title":"anchor","price":price}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reader().reload().unwrap();
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    manager.search_with_options("ranked", "", &opts).unwrap();
    let before = index.converter().decoded_document_count();
    let result = manager
        .search_with_options("ranked", "anchor", &opts)
        .unwrap();
    let expected: Vec<_> = (3981..=4000).rev().map(|i| format!("r{i:04}")).collect();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
    let decoded = index.converter().decoded_document_count() - before;
    assert!(
        decoded <= 50,
        "warm ranking decoded {decoded} records for a 50-record retention window"
    );

    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.delete_term(tantivy::Term::from_field_text(
        index.inner().schema().get_field("_id").unwrap(),
        "r4000",
    ));
    let replacement =
        Document::from_json(&json!({"objectID":"replacement","title":"anchor","price":-1}))
            .unwrap();
    writer
        .add_document(
            index
                .converter()
                .to_tantivy(&replacement, Some(&settings))
                .unwrap(),
        )
        .unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reader().reload().unwrap();
    let before = index.converter().decoded_document_count();
    let result = manager
        .search_with_options("ranked", "anchor", &opts)
        .unwrap();
    let expected: Vec<_> = std::iter::once("replacement".to_string())
        .chain((3981..4000).rev().map(|i| format!("r{i:04}")))
        .collect();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
    let decoded = index.converter().decoded_document_count() - before;
    assert!(
        decoded <= 51,
        "a new one-record segment caused {decoded} decodes instead of at most 51"
    );
}

#[tokio::test]
async fn ranking_columns_merge_canonical_mixed_values_across_segments() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
        ranking: Some(vec!["asc(price)".into(), "custom".into()]),
        custom_ranking: Some(vec!["desc(tie)".into()]),
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(temp.path().join("ranked/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ranked");
    let index = manager.get_or_load("ranked").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    for batch in [
        vec![
            json!({"objectID":"A","price":100,"tie":0}),
            json!({"objectID":"B","price":200,"tie":0}),
        ],
        vec![
            json!({"objectID":"C","price":1,"tie":0}),
            json!({"objectID":"D","price":2,"tie":0}),
            json!({"objectID":"F","price":1.0,"tie":5}),
            json!({"objectID":"E","tie":0}),
            json!({"objectID":"G","price":[0],"tie":10}),
        ],
    ] {
        for mut body in batch {
            body["title"] = json!("anchor");
            let doc = Document::from_json(&body).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
    }
    drop(writer);
    index.reader().reload().unwrap();
    assert_eq!(index.reader().searcher().segment_readers().len(), 2);
    for query in ["", "anchor"] {
        let result = manager
            .search_with_options("ranked", query, &SearchOptions::default())
            .unwrap();
        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.document.id.as_str())
                .collect::<Vec<_>>(),
            vec!["F", "C", "D", "A", "B", "G", "E"]
        );
    }
}

#[tokio::test]
async fn fast_keys_match_the_complete_ranker_across_formulas_and_segments() {
    use super::{
        FastRankingComputer, GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode,
    };
    use std::sync::Arc;
    use tantivy::collector::TopDocs;
    use tantivy::query::AllQuery;

    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let index = manager.get_or_load("ranked").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    let paths = vec!["title".into(), "subtitle".into()];
    let settings = IndexSettings {
        searchable_attributes: Some(paths.clone()),
        ..Default::default()
    };
    let bodies = [
        json!({"objectID":"A","title":"anchor","subtitle":"other","price":1,"tie":1}),
        json!({"objectID":"B","title":"anchor more","subtitle":"anchor","price":1.0,"tie":2}),
        json!({"objectID":"C","title":"anchors","subtitle":"other","price":2.5,"tie":0}),
        json!({"objectID":"D","title":"anhor","subtitle":"anchor more","price":null,"tie":1}),
        json!({"objectID":"E","title":"other","subtitle":"anchor","tie":2}),
        json!({"objectID":"F","title":"anchor","subtitle":"other","price":9007199254740993_u64,"tie":1}),
        json!({"objectID":"G","title":"anchor","subtitle":"other","price":9007199254740992.0,"tie":2}),
        json!({"objectID":"H","title":"anchor","subtitle":"other","price":"2","tie":0}),
        json!({"objectID":"I","title":"anchor","subtitle":"other","price":[0],"tie":1}),
        json!({"objectID":"J","title":"anchor","subtitle":"other","price":18446744073709551615_u64,"tie":2}),
    ];
    for batch in bodies.chunks(5) {
        for body in batch {
            let doc = Document::from_json(body).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
    }
    drop(writer);
    index.reader().reload().unwrap();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 2);
    for formula in [
        None,
        Some(vec!["desc(price)".into(), "exact".into(), "custom".into()]),
        Some(vec!["exact".into(), "asc(price)".into(), "custom".into()]),
    ] {
        for direction in ["asc", "desc"] {
            let settings = IndexSettings {
                ranking: formula.clone(),
                custom_ranking: Some(vec![format!("{direction}(price)"), "desc(tie)".into()]),
                ..settings.clone()
            };
            for query in ["", "anchor", "anch", "anhor", "other"] {
                let plan = Arc::new(
                    GlobalRankingPlan::basic(query, &paths, Some(&settings))
                        .with_column_cache(Arc::clone(&index.ranking_columns)),
                );
                let fast = FastRankingComputer::prepare(
                    Arc::clone(&plan),
                    &searcher,
                    &index.converter(),
                    &index.inner().schema(),
                )
                .unwrap()
                .expect("dense scalar text is eligible");
                let actual = searcher
                    .search(&AllQuery, &TopDocs::with_limit(10).order_by(fast))
                    .unwrap();
                let actual: Vec<_> = actual
                    .into_iter()
                    .map(|(_, address)| {
                        index
                            .converter()
                            .from_tantivy(
                                searcher.doc(address).unwrap(),
                                &index.inner().schema(),
                                String::new(),
                            )
                            .unwrap()
                            .id
                    })
                    .collect();
                let expected = searcher
                    .search(
                        &AllQuery,
                        &GlobalRankingCollector::new(
                            plan,
                            index.converter(),
                            index.inner().schema(),
                            RankingCollectionMode::Top {
                                window: 10,
                                average: 0.0,
                                threshold: None,
                            },
                        ),
                    )
                    .unwrap();
                assert_eq!(
                    actual,
                    expected
                        .documents
                        .iter()
                        .map(|d| d.document.id.clone())
                        .collect::<Vec<_>>(),
                    "query={query}, direction={direction}, formula={formula:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn fast_text_defers_nested_and_multivalued_paths_to_the_exact_ranker() {
    use super::{FastRankingComputer, GlobalRankingPlan};
    use std::sync::Arc;
    for title in [json!({"nested":"anchor"}), json!(["anchor", "other"])] {
        let temp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(temp.path());
        manager.create_tenant("ranked").unwrap();
        let index = manager.get_or_load("ranked").unwrap();
        let paths = vec!["title".into(), "subtitle".into()];
        let settings = IndexSettings {
            searchable_attributes: Some(paths.clone()),
            custom_ranking: Some(vec!["asc(price)".into()]),
            ..Default::default()
        };
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        for body in [
            json!({"objectID":"A","title":"other","subtitle":"anchor","price":1}),
            json!({"objectID":"B","title":title,"subtitle":"other","price":2}),
        ] {
            let doc = Document::from_json(&body).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        }
        writer.commit().unwrap();
        drop(writer);
        index.reader().reload().unwrap();
        let plan = Arc::new(
            GlobalRankingPlan::basic("anchor", &paths, Some(&settings))
                .with_column_cache(Arc::clone(&index.ranking_columns)),
        );
        assert!(FastRankingComputer::prepare(
            plan,
            &index.reader().searcher(),
            &index.converter(),
            &index.inner().schema()
        )
        .unwrap()
        .is_none());
    }
}
