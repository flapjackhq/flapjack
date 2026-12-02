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

#[test]
fn unordered_attributes_keep_inter_term_proximity() {
    let terms = vec!["hello".into(), "world".into()];
    let tokens = vec![(0, vec!["hello".into(), "alpha".into(), "world".into()])];
    assert_eq!(
        super::compute_proximity_score(
            &terms,
            &tokens,
            &[false, false],
            1,
            &std::collections::HashSet::from([0])
        ),
        2,
        "Algolia unordered(title) still reports proximityDistance=2"
    );
}

fn extended_ranking_fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<IndexManager>,
    std::sync::Arc<crate::index::Index>,
    IndexSettings,
) {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        custom_ranking: Some(vec!["asc(price)".into()]),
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
        let mut body = json!({"objectID":format!("r{i:04}"), "tie":i, "flag":i%4==0});
        if i % 13 != 0 {
            body["price"] = if i % 2 == 0 {
                json!(4000 - i)
            } else {
                json!((4000 - i) as f64 + 0.25)
            };
        }
        match i % 4 {
            0 => {
                body["title"] = json!("anchor cobalt");
                body["boost"] = json!("yes");
                body["tier"] = json!(2);
            }
            1 => {
                body["title"] = json!("cobalt anchor");
                body["boost"] = json!(["no", "yes"]);
                body["tier"] = json!(2.0);
            }
            2 => {
                body["title"] = json!("");
                body["description"] = json!("anhor cobalt");
                body["boost"] = json!("YES");
                body["tier"] = json!("2");
            }
            _ => {
                body["other"] = json!("anchor cobalt");
                body["boost"] = json!(false);
                body["tier"] = json!(3);
            }
        }
        for field in ["title", "description"] {
            if let Some(text) = body[field].as_str().filter(|text| !text.is_empty()) {
                body[field] = json!(format!("{text} unique{i:04}"));
            }
        }
        let doc = Document::from_json(&body).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % 1000 == 999 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reader().reload().unwrap();
    (temp, manager, index, settings)
}

#[tokio::test]
async fn multiword_optional_and_sparse_ranking_use_exact_fast_fields() {
    use super::{
        FastRankingComputer, GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode,
    };
    use std::sync::Arc;
    use tantivy::{collector::TopDocs, query::AllQuery};
    let (_temp, _manager, index, settings) = extended_ranking_fixture();
    let searcher = index.reader().searcher();
    assert!(searcher.segment_readers().len() >= 2);
    for query in [
        "anchor cobalt",
        "anhor cobalt",
        "anchor cob",
        "anchor anchor cobalt",
        "anchor unique3996",
        "unique3996 cobalt",
        "anchor",
    ] {
        for proximity_attribute in [false, true] {
            for boosted in [false, true] {
                let settings = IndexSettings {
                    attribute_criteria_computed_by_min_proximity: Some(proximity_attribute),
                    ranking: Some(vec![
                        "typo".into(),
                        "words".into(),
                        "filters".into(),
                        "proximity".into(),
                        "attribute".into(),
                        "exact".into(),
                        "custom".into(),
                    ]),
                    custom_ranking: Some(vec!["asc(price)".into(), "desc(tie)".into()]),
                    ..settings.clone()
                };
                let mut plan = GlobalRankingPlan::basic(
                    query,
                    settings.searchable_attributes.as_ref().unwrap(),
                    Some(&settings),
                )
                .with_column_cache(Arc::clone(&index.ranking_columns));
                plan.all_query_words_optional = true;
                plan.disable_exact_on_attributes = vec!["description".into()];
                if boosted {
                    plan.optional_filter_groups = Some(vec![
                        vec![
                            ("boost".into(), "yes".into(), 10.0),
                            ("tier".into(), "2".into(), 4.0),
                        ],
                        vec![("flag".into(), "true".into(), 3.0)],
                    ]);
                }
                let plan = Arc::new(plan);
                let fast = FastRankingComputer::prepare(
                    Arc::clone(&plan),
                    &searcher,
                    &index.converter(),
                    &index.inner().schema(),
                )
                .unwrap()
                .expect("multiword, boosts and sparse scalar text must use exact columnar keys");
                let actual = searcher
                    .search(&AllQuery, &TopDocs::with_limit(75).order_by(fast))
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
                                window: 75,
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
                    "query={query}, proximity_attribute={proximity_attribute}, boosted={boosted}"
                );
            }
        }
    }
}

#[tokio::test]
async fn sparse_multiword_and_boosted_queries_decode_only_retained_hits() {
    let (_temp, manager, index, _settings) = extended_ranking_fixture();
    manager
        .search_with_options(
            "ranked",
            "",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    let groups = vec![
        vec![
            ("boost".into(), "yes".into(), 10.0),
            ("tier".into(), "2".into(), 4.0),
        ],
        vec![("flag".into(), "true".into(), 3.0)],
    ];
    for (query, boosted) in [
        ("anchor cobalt", false),
        ("anchor cob", false),
        ("anchor", true),
    ] {
        let before = index.converter().decoded_document_count();
        let result = manager
            .search_with_options(
                "ranked",
                query,
                &SearchOptions {
                    limit: 20,
                    optional_filter_specs: boosted.then_some(groups.as_slice()),
                    ..Default::default()
                },
            )
            .unwrap();
        let expected: Vec<_> = (0..4001)
            .rev()
            .filter(|i| i % 13 != 0 && if boosted { i % 4 == 0 } else { i % 4 <= 1 })
            .take(20)
            .map(|i| format!("r{i:04}"))
            .collect();
        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.document.id.clone())
                .collect::<Vec<_>>(),
            expected,
            "query={query}"
        );
        let decoded = index.converter().decoded_document_count() - before;
        assert!(
            decoded <= 50,
            "query={query}, decoded {decoded} records for a 50-record retention window"
        );
    }
}

#[tokio::test]
async fn alternating_static_formulas_reuse_bounded_complete_orders() {
    use std::sync::Arc;
    let (_temp, _manager, index, _settings) = extended_ranking_fixture();
    let readers = index.reader().searcher();
    let columns = index
        .ranking_columns
        .prepare(
            &["price".into(), "tie".into()],
            readers.segment_readers(),
            &index.converter(),
            &index.inner().schema(),
        )
        .unwrap()
        .unwrap();
    for data in columns {
        let ascending = data.complete_order(&[(0, true)]).unwrap();
        let descending = data.complete_order(&[(0, false)]).unwrap();
        assert_eq!(ascending.len(), data.ids.len());
        assert_eq!(descending.len(), data.ids.len());
        for (order, direction) in [(&ascending, true), (&descending, false)] {
            assert!(order
                .windows(2)
                .all(|pair| data.columns[0].rank(pair[0], direction)
                    <= data.columns[0].rank(pair[1], direction)));
            assert_eq!(
                order
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>(),
                (0..data.ids.len() as u32).collect()
            );
        }
        assert!(
            Arc::ptr_eq(&ascending, &data.complete_order(&[(0, true)]).unwrap()),
            "alternating formulas must reuse their complete exact orders"
        );
        assert!(Arc::ptr_eq(
            &descending,
            &data.complete_order(&[(0, false)]).unwrap()
        ));
        for formula in [vec![(1, true)], vec![(1, false)], vec![]] {
            data.complete_order(&formula).unwrap();
        }
        assert!(
            !Arc::ptr_eq(&ascending, &data.complete_order(&[(0, true)]).unwrap()),
            "the fifth formula must evict the least recently used of four complete orders"
        );
    }
}

#[tokio::test]
async fn optional_numeric_boosts_preserve_stored_integer_and_float_coercion() {
    let (_temp, manager, _index, settings) = extended_ranking_fixture();
    let settings = IndexSettings {
        ranking: Some(vec!["filters".into(), "custom".into()]),
        ..settings
    };
    let groups = vec![vec![("tier".into(), "2.0".into(), 10.0)]];
    let result = manager
        .search_with_options(
            "ranked",
            "anchor",
            &SearchOptions {
                limit: 20,
                settings_override: Some(&settings),
                optional_filter_specs: Some(&groups),
                ..Default::default()
            },
        )
        .unwrap();
    // The existing canonical matcher parses decimal text for stored floats,
    // while integer records require an integer string. Fast columns may erase
    // the source numeric type, so they cannot guess this membership.
    let expected: Vec<_> = (0..4001)
        .rev()
        .filter(|i| i % 4 == 1 && i % 13 != 0)
        .take(20)
        .map(|i| format!("r{i:04}"))
        .collect();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[tokio::test]
async fn saturated_attribute_proximity_keeps_the_matching_path() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        attribute_criteria_computed_by_min_proximity: Some(true),
        custom_ranking: Some(vec!["asc(price)".into()]),
        ..Default::default()
    };
    settings
        .save(temp.path().join("ranked/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ranked");
    manager.add_documents_sync("ranked",vec![
        Document::from_json(&json!({"objectID":"title_first","title":"anchor cobalt","price":100})).unwrap(),
        Document::from_json(&json!({"objectID":"description_second","description":"anchor cobalt","price":0})).unwrap(),
    ]).await.unwrap();
    let result = manager
        .search_with_options(
            "ranked",
            "anchor cobalt",
            &SearchOptions {
                min_proximity: Some(u32::MAX),
                limit: 2,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.as_str())
            .collect::<Vec<_>>(),
        ["title_first", "description_second"]
    );
}
