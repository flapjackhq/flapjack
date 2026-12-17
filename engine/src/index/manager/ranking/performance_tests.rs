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
    index.reload().unwrap().build();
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
    index.reload().unwrap().build();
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
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 2);
    for query in ["", "anchor"] {
        let result = manager
            .search_with_options("ranked", query, &SearchOptions::default())
            .unwrap();
        // Deliberate difference from the stored-record ranker this replaced:
        // G's one-element array `[0]` ranks as 0, not as missing, because a
        // fast column stores `[0]` and `0` alike.
        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.document.id.as_str())
                .collect::<Vec<_>>(),
            vec!["G", "F", "C", "D", "A", "B", "E"]
        );
    }
}

#[tokio::test]
async fn fast_keys_match_the_complete_ranker_across_formulas_and_segments() {
    use super::{GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode};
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
        // Integers and floats near the edge of exact float integers. Past
        // 2^53 a shared float column rounds, so such a segment takes the
        // exact ranker (pinned in `integers_beyond_float_precision_take_the_existing_path`).
        json!({"objectID":"F","title":"anchor","subtitle":"other","price":4503599627370497_u64,"tie":1}),
        json!({"objectID":"G","title":"anchor","subtitle":"other","price":4503599627370496.0,"tie":2}),
        json!({"objectID":"H","title":"anchor","subtitle":"other","price":"2","tie":0}),
        json!({"objectID":"I","title":"anchor","subtitle":"other","price":[0],"tie":1}),
        json!({"objectID":"J","title":"anchor","subtitle":"other","price":-9007199254740991_i64,"tie":2}),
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
    index.reload().unwrap().build();
    // The plans below rank under settings the index never saved.
    index.build_static_ranks_for_test(&["price", "tie"]);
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
                let fast = prepare_fast(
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
    use super::GlobalRankingPlan;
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
        index.reload().unwrap().build();
        // Static arrays exist, so only the text shape can refuse the fast key.
        index.build_static_ranks_for_test(&["price"]);
        let plan = Arc::new(
            GlobalRankingPlan::basic("anchor", &paths, Some(&settings))
                .with_column_cache(Arc::clone(&index.ranking_columns)),
        );
        assert!(prepare_fast(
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
    index.reload().unwrap().build();
    (temp, manager, index, settings)
}

#[tokio::test]
async fn multiword_optional_and_sparse_ranking_use_exact_fast_fields() {
    use super::{GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode};
    use std::sync::Arc;
    use tantivy::{collector::TopDocs, query::AllQuery};
    let (_temp, _manager, index, settings) = extended_ranking_fixture();
    // The plans below also rank by `tie`, which the saved settings do not.
    index.build_static_ranks_for_test(&["price", "tie"]);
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
                let fast = prepare_fast(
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
    index.build_static_ranks_for_test(&["price", "tie"]);
    let columns = index
        .ranking_columns
        .lookup(
            &["price".into(), "tie".into()],
            readers.segment_readers(),
            None,
        )
        .unwrap()
        .ok()
        .unwrap();
    for data in columns {
        let ascending = data.complete_order(&[(0, true)]).unwrap();
        let descending = data.complete_order(&[(0, false)]).unwrap();
        assert_eq!(ascending.len(), data.id_ranks.len());
        assert_eq!(descending.len(), data.id_ranks.len());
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
                (0..data.id_ranks.len() as u32).collect()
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

/// Each segment's arrays for `price` and `tie`.
fn price_and_tie_columns() -> (
    tempfile::TempDir,
    Vec<std::sync::Arc<super::prepared::RankingColumns>>,
) {
    let (temp, _manager, index, _settings) = extended_ranking_fixture();
    let readers = index.reader().searcher();
    index.build_static_ranks_for_test(&["price", "tie"]);
    let columns = index
        .ranking_columns
        .lookup(
            &["price".into(), "tie".into()],
            readers.segment_readers(),
            None,
        )
        .unwrap()
        .ok()
        .unwrap();
    (temp, columns)
}

/// Red: with four orders cached, a fifth order's lookup misses and starts
/// no background sort, so none of the four is evicted.
#[tokio::test]
async fn a_full_order_cache_starts_no_sort() {
    use std::sync::Arc;
    let (_temp, columns) = price_and_tie_columns();
    for data in columns {
        let four = [
            vec![(0, true)],
            vec![(0, false)],
            vec![(1, true)],
            vec![(1, false)],
        ];
        let kept: Vec<_> = four
            .iter()
            .map(|formula| data.complete_order(formula).unwrap())
            .collect();
        assert!(data.cached_order(&[]).unwrap().is_none());
        super::count_rank_tests::settle();
        assert!(
            data.cached_order(&[]).unwrap().is_none(),
            "the fifth was sorted"
        );
        for (formula, order) in four.iter().zip(&kept) {
            let cached = data.cached_order(formula).unwrap().expect("still cached");
            assert!(Arc::ptr_eq(order, &cached), "{formula:?} was evicted");
        }
    }
}

/// Red: over the process-wide cap of background sorts, a miss starts none.
#[tokio::test]
async fn over_the_sort_cap_a_miss_starts_nothing() {
    use super::prepared::SORT_CAP;
    let (_temp, columns) = price_and_tie_columns();
    // The configured price order is prepared with the arrays. Use an
    // unconfigured tie order to keep testing a real cache miss.
    SORT_CAP.with(|cap| cap.set(0));
    for data in &columns {
        assert!(data.cached_order(&[(1, true)]).unwrap().is_none());
    }
    SORT_CAP.with(|cap| cap.set(2));
    super::count_rank_tests::settle();
    for data in &columns {
        // Nothing was sorted: still a miss (this lookup starts the sort).
        assert!(data.cached_order(&[(1, true)]).unwrap().is_none());
    }
}

/// Red: a walk-shaped search never waits on the order lock (an empty-query
/// search sorting under it): the lookup misses at once.
#[tokio::test]
async fn a_held_order_lock_is_a_miss() {
    let (_temp, columns) = price_and_tie_columns();
    let data = &columns[0];
    let (holder, release, waiting) = data.hold_orders_for_test();
    let started = std::time::Instant::now();
    assert!(data.cached_order(&[(0, true)]).unwrap().is_none());
    assert!(
        waiting.load(std::sync::atomic::Ordering::SeqCst),
        "lookup must return a miss while the order lock is still held"
    );
    eprintln!(
        "order miss before lock release: {:.6}s",
        started.elapsed().as_secs_f64()
    );
    release.send(()).unwrap();
    holder.join().unwrap();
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

/// Distinct (path, whole value) pairs among the records whose ids are given.
fn distinct_values(bodies: &[serde_json::Value], ids: &[String], paths: &[&str]) -> usize {
    bodies
        .iter()
        .filter(|body| ids.iter().any(|id| body["objectID"] == json!(id)))
        .flat_map(|body| {
            paths
                .iter()
                .filter_map(|path| body[*path].as_str().map(|value| (*path, value.to_string())))
        })
        .collect::<std::collections::HashSet<_>>()
        .len()
}

#[tokio::test]
async fn text_ranks_cover_only_values_that_matching_records_hold() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let paths = ["title", "subtitle"];
    let settings = IndexSettings {
        searchable_attributes: Some(paths.iter().map(|p| p.to_string()).collect()),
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
    // 3000 records, every whole value unique; 120 hold "needle" and 60 of
    // those also hold "cobalt". At least 50 hits keep each search to one
    // execution: fewer re-execute the query with split alternatives.
    let mut bodies = Vec::new();
    for i in 0..3000 {
        let mut title = format!("plain title {i}");
        let mut subtitle = format!("plain subtitle {i}");
        if i % 25 == 3 {
            title = format!("needle title {i}");
        }
        if i % 50 == 3 {
            subtitle = format!("cobalt subtitle {i}");
        }
        let body = json!({"objectID": format!("r{i:04}"), "title": title, "subtitle": subtitle});
        let doc = Document::from_json(&body).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        bodies.push(body);
        if i % 1000 == 999 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    for (query, cobalt) in [("needle", false), ("needl", false), ("needle cobalt", true)] {
        let matching: Vec<String> = bodies
            .iter()
            .filter(|body| body["title"].as_str().unwrap().starts_with("needle"))
            .filter(|body| !cobalt || body["subtitle"].as_str().unwrap().starts_with("cobalt"))
            .map(|body| body["objectID"].as_str().unwrap().to_string())
            .collect();
        let before = index.converter().ranked_dictionary_value_count();
        let result = manager.search_with_options("ranked", query, &opts).unwrap();
        let ranked = index.converter().ranked_dictionary_value_count() - before;
        assert_eq!(result.total, matching.len(), "query={query}");
        let bound = distinct_values(&bodies, &matching, &paths);
        assert!(
            ranked <= bound,
            "query={query} ranked {ranked} dictionary values; matching records hold {bound}"
        );
    }
}

/// One random record. Array and nested values appear only when `shapes`.
pub(super) fn random_record(
    rng: &mut rand::rngs::StdRng,
    id: &str,
    shapes: bool,
) -> serde_json::Value {
    use rand::seq::SliceRandom;
    use rand::Rng;
    const WORDS: &[&str] = &[
        "anchor",
        "anchors",
        "anhor",
        "ancor",
        "cobalt",
        "cobalts",
        "coblat",
        "harbor",
        "harbour",
        "lighthouse",
        "lighthose",
        "seaside",
        "sea",
        "see",
        "marine",
        "marina",
        "ocean",
        "oceans",
        "tide",
        "tides",
        "wave",
        "waves",
        "an",
        "a",
        "b",
        "Anchor",
    ];
    let text = |rng: &mut rand::rngs::StdRng| -> serde_json::Value {
        match rng.gen_range(0..100) {
            0..=9 => json!(""),
            10..=13 => json!("-- ++"),
            14..=16 if shapes => json!([WORDS.choose(rng).unwrap(), WORDS.choose(rng).unwrap()]),
            17..=18 if shapes => json!({"inner": WORDS.choose(rng).unwrap()}),
            _ => {
                let count = rng.gen_range(1..=6);
                json!((0..count)
                    .map(|_| *WORDS.choose(rng).unwrap())
                    .collect::<Vec<_>>()
                    .join(" "))
            }
        }
    };
    let mut body = json!({"objectID": id, "tie": rng.gen_range(0..4)});
    for path in ["title", "subtitle", "body", "other"] {
        if rng.gen_range(0..100) >= 15 {
            body[path] = text(rng);
        }
    }
    match rng.gen_range(0..5) {
        0 => {}
        1 => body["price"] = json!(rng.gen_range(0..5)),
        2 => body["price"] = json!(rng.gen_range(0..5) as f64 + 0.5),
        _ => body["price"] = json!(rng.gen_range(0..3)),
    }
    body["boost"] = json!(["yes", "no", "YES"].choose(rng).unwrap());
    body
}

pub(super) fn random_query(rng: &mut rand::rngs::StdRng) -> String {
    use rand::seq::SliceRandom;
    use rand::Rng;
    const WORDS: &[&str] = &[
        "anchor",
        "cobalt",
        "harbor",
        "lighthouse",
        "seaside",
        "sea",
        "marine",
        "ocean",
        "tide",
        "wave",
        "an",
    ];
    let word = |rng: &mut rand::rngs::StdRng| WORDS.choose(rng).unwrap().to_string();
    let typo = |word: &str, at: usize| {
        let mut chars: Vec<char> = word.chars().collect();
        let at = at.min(chars.len() - 1);
        chars[at] = if chars[at] == 'x' { 'q' } else { 'x' };
        chars.into_iter().collect::<String>()
    };
    match rng.gen_range(0..8) {
        0 => word(rng),
        1 => {
            let w = word(rng);
            w[..rng.gen_range(1..=w.len().min(3))].to_string()
        }
        2 => {
            let w = word(rng);
            typo(&w, rng.gen_range(1..6))
        }
        3 => typo(&typo("lighthouse", 2), 6),
        4 => format!("{} {}", word(rng), word(rng)),
        5 => {
            let (a, b, last) = (word(rng), word(rng), word(rng));
            format!("{a} {b} {}", &last[..rng.gen_range(1..=last.len())])
        }
        6 => {
            let (w, other) = (word(rng), word(rng));
            format!("{w} {w} {other}")
        }
        _ => {
            let (a, b) = (word(rng), word(rng));
            format!("{} {b}", typo(&a, 2))
        }
    }
}

/// Fast keys must give exactly the complete ranker's order, over random
/// corpora (several segments, deletions, empty, missing, array and nested
/// values) and random queries, formulas and matching sets.
#[tokio::test]
async fn fast_keys_match_the_complete_ranker_on_random_corpora() {
    use super::{GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode};
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::{Rng, SeedableRng};
    use std::sync::Arc;
    use tantivy::collector::TopDocs;
    use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, TermQuery};
    use tantivy::schema::IndexRecordOption;

    let paths: Vec<String> = vec!["title".into(), "subtitle".into(), "body".into()];
    let (mut cases, mut fast_cases, mut digest) = (0usize, 0usize, 0xcbf2_9ce4_8422_2325u64);
    for seed in 0..12u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let temp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(temp.path());
        manager.create_tenant("ranked").unwrap();
        let index = manager.get_or_load("ranked").unwrap();
        let id_field = index.inner().schema().get_field("_id").unwrap();
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        let settings = IndexSettings {
            searchable_attributes: Some(paths.clone()),
            ..Default::default()
        };
        let shapes = seed % 4 == 3;
        let records = rng.gen_range(40..140);
        let mut alive: Vec<String> = Vec::new();
        for i in 0..records {
            // Ids with mixed case, punctuation and non-ASCII bytes order
            // bytewise; reused ids replace earlier records.
            let id = match rng.gen_range(0..10) {
                0 if !alive.is_empty() => alive.choose(&mut rng).unwrap().clone(),
                1 => format!("R{i}"),
                2 => format!("é{i}"),
                3 => format!("r-{i}"),
                _ => format!("r{:03}", i),
            };
            writer.delete_term(tantivy::Term::from_field_text(id_field, &id));
            alive.retain(|known| known != &id);
            let doc = Document::from_json(&random_record(&mut rng, &id, shapes)).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
            alive.push(id);
            if rng.gen_range(0..30) == 0 || i == records / 2 {
                writer.commit().unwrap();
            }
            if rng.gen_range(0..20) == 0 {
                let gone = alive.swap_remove(rng.gen_range(0..alive.len()));
                writer.delete_term(tantivy::Term::from_field_text(id_field, &gone));
            }
        }
        writer.commit().unwrap();
        drop(writer);
        index.reload().unwrap().build();
        // Random formulas rank under settings the index never saved.
        index.build_static_ranks_for_test(&["price", "tie"]);
        let searcher = index.reader().searcher();
        assert!(
            searcher.segment_readers().len() > 1,
            "seed={seed} must rank across segments"
        );
        for _ in 0..40 {
            let query = random_query(&mut rng);
            let custom = match rng.gen_range(0..3) {
                0 => None,
                1 => Some(vec!["asc(price)".into(), "desc(tie)".into()]),
                _ => Some(vec!["desc(price)".into()]),
            };
            let ranking = match rng.gen_range(0..4) {
                0 => None,
                1 => Some(vec![
                    "typo".into(),
                    "words".into(),
                    "filters".into(),
                    "proximity".into(),
                    "attribute".into(),
                    "exact".into(),
                    "custom".into(),
                ]),
                2 => Some(vec!["exact".into(), "asc(price)".into(), "custom".into()]),
                _ => Some(vec![
                    "words".into(),
                    "typo".into(),
                    "attribute".into(),
                    "custom".into(),
                ]),
            };
            let searchable = if rng.gen_bool(0.3) {
                vec!["title".into(), "unordered(subtitle)".into(), "body".into()]
            } else {
                paths.clone()
            };
            let one_typo = rng.gen_range(1..=5);
            let settings = IndexSettings {
                ranking,
                custom_ranking: custom,
                searchable_attributes: Some(searchable),
                attribute_criteria_computed_by_min_proximity: Some(rng.gen_bool(0.3)),
                min_word_size_for_1_typo: one_typo,
                min_word_size_for_2_typos: rng.gen_range(one_typo..=9),
                ..Default::default()
            };
            let query_type = *["prefixLast", "prefixAll", "prefixNone"]
                .choose(&mut rng)
                .unwrap();
            let exact_mode = *["attribute", "word", "none"].choose(&mut rng).unwrap();
            let mut plan = GlobalRankingPlan::new(super::comparison::Stage2RankingContext {
                query_text: &query,
                searchable_paths: &paths,
                settings: Some(&settings),
                synonym_store: None,
                plural_map: None,
                query_type,
                optional_filter_groups: None,
                sum_or_filters_scores: false,
                exact_on_single_word_query: exact_mode,
                disable_exact_on_attributes: &[],
                custom_normalization: &[],
                keep_diacritics_on_characters: "",
                camel_case_attributes: &[],
                all_query_words_optional: false,
                relevancy_strictness: None,
                min_proximity: None,
            })
            .with_column_cache(Arc::clone(&index.ranking_columns));
            plan.all_query_words_optional = rng.gen_bool(0.3);
            if rng.gen_bool(0.3) {
                plan.disable_exact_on_attributes = vec!["body".into()];
            }
            if rng.gen_bool(0.3) {
                plan.optional_filter_groups = Some(vec![vec![("boost".into(), "yes".into(), 2.0)]]);
            }
            let plan = Arc::new(plan);
            // The ranker must not depend on why records match, so random
            // subsets stand in for text matches and filters.
            let fraction = [0.03, 0.3, 0.8, 1.0].choose(&mut rng).copied().unwrap();
            let matching: Box<dyn Query> = if fraction == 1.0 {
                Box::new(AllQuery)
            } else {
                let mut chosen: Vec<_> = alive
                    .iter()
                    .filter(|_| rng.gen_bool(fraction))
                    .map(|id| -> (Occur, Box<dyn Query>) {
                        (
                            Occur::Should,
                            Box::new(TermQuery::new(
                                tantivy::Term::from_field_text(id_field, id),
                                IndexRecordOption::Basic,
                            )),
                        )
                    })
                    .collect();
                if chosen.is_empty() {
                    chosen.push((Occur::Should, Box::new(AllQuery)));
                }
                Box::new(BooleanQuery::new(chosen))
            };
            for window in [alive.len() + 3, 7] {
                cases += 1;
                let context = format!(
                    "seed={seed} query={query:?} window={window} fraction={fraction} \
                     query_type={query_type} exact={exact_mode} \
                     optional={} filters={} settings={settings:?}",
                    plan.all_query_words_optional,
                    plan.optional_filter_groups.is_some()
                );
                let expected: Vec<_> = searcher
                    .search(
                        matching.as_ref(),
                        &GlobalRankingCollector::new(
                            Arc::clone(&plan),
                            index.converter(),
                            index.inner().schema(),
                            RankingCollectionMode::Top {
                                window,
                                average: 0.0,
                                threshold: None,
                            },
                        ),
                    )
                    .unwrap()
                    .documents
                    .into_iter()
                    .map(|d| d.document.id)
                    .collect();
                let Some(fast) = prepare_fast(
                    Arc::clone(&plan),
                    &searcher,
                    &index.converter(),
                    &index.inner().schema(),
                )
                .unwrap() else {
                    continue;
                };
                fast_cases += 1;
                let ids = |hits: Vec<(super::fast::GlobalRankKey, tantivy::DocAddress)>| {
                    hits.into_iter()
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
                        .collect::<Vec<_>>()
                };
                let lazy = searcher
                    .search(
                        matching.as_ref(),
                        &TopDocs::with_limit(window).order_by(fast.clone()),
                    )
                    .unwrap();
                fast.check_errors().unwrap();
                let lazy = ids(lazy);
                for byte in lazy.iter().flat_map(|id| id.bytes().chain([0])) {
                    digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                }
                assert_eq!(lazy, expected, "one value at a time: {context}");
                let batched = searcher
                    .search(matching.as_ref(), &fast.collector(window))
                    .unwrap();
                fast.check_errors().unwrap();
                assert_eq!(ids(batched), expected, "ordered pass: {context}");
            }
        }
    }
    eprintln!("random parity: {cases} cases, {fast_cases} on fast keys, digest {digest:016x}");
    assert!(cases >= 900, "{cases} cases");
    assert!(
        fast_cases * 2 >= cases,
        "only {fast_cases} of {cases} cases used fast keys"
    );
}

#[tokio::test]
async fn cold_ranking_without_custom_fields_decodes_only_the_returned_window() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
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
    for i in 0..3000 {
        let doc = Document::from_json(
            &json!({"objectID": format!("r{i:04}"), "title": format!("anchor {i}")}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % 1000 == 999 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    let before = index.converter().decoded_document_count();
    let result = manager
        .search_with_options(
            "ranked",
            "anchor",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    // Every text rank ties, so the greatest ids come first.
    let expected: Vec<_> = (2980..3000).rev().map(|i| format!("r{i:04}")).collect();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
    // Searches retain at least 50 candidates for stable pagination.
    let decoded = index.converter().decoded_document_count() - before;
    assert!(
        decoded <= 50,
        "the first query decoded {decoded} records for a 50-record retention window"
    );
}

/// Ids, in order, of the complete ranker's and the fast collector's top
/// `window` for `query` (fast `None` when the plan cannot use fast keys).
#[allow(clippy::type_complexity)]
fn reference_and_fast(
    index: &crate::index::Index,
    plan: std::sync::Arc<super::GlobalRankingPlan>,
    query: &dyn tantivy::query::Query,
    window: usize,
) -> (Vec<String>, Option<Vec<String>>) {
    use super::{GlobalRankingCollector, RankingCollectionMode};
    let searcher = index.reader().searcher();
    let expected = searcher
        .search(
            query,
            &GlobalRankingCollector::new(
                std::sync::Arc::clone(&plan),
                index.converter(),
                index.inner().schema(),
                RankingCollectionMode::Top {
                    window,
                    average: 0.0,
                    threshold: None,
                },
            ),
        )
        .unwrap()
        .documents
        .into_iter()
        .map(|d| d.document.id)
        .collect();
    let Some(fast) =
        prepare_fast(plan, &searcher, &index.converter(), &index.inner().schema()).unwrap()
    else {
        return (expected, None);
    };
    let hits = searcher.search(query, &fast.collector(window)).unwrap();
    fast.check_errors().unwrap();
    let ids = hits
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
    (expected, Some(ids))
}

/// Records whose text holds `word` as a whole token in any searchable path.
fn text_query(index: &crate::index::Index, words: &[&str]) -> Box<dyn tantivy::query::Query> {
    use tantivy::query::{BooleanQuery, Occur, TermQuery};
    let field = index.inner().schema().get_field("_json_exact").unwrap();
    let clauses = words
        .iter()
        .map(|word| -> (Occur, Box<dyn tantivy::query::Query>) {
            let paths = ["title", "subtitle", "body"]
                .iter()
                .map(|path| -> (Occur, Box<dyn tantivy::query::Query>) {
                    let mut term = tantivy::Term::from_field_json_path(field, path, false);
                    term.append_type_and_str(word);
                    (
                        Occur::Should,
                        Box::new(TermQuery::new(
                            term,
                            tantivy::schema::IndexRecordOption::Basic,
                        )),
                    )
                })
                .collect();
            (Occur::Must, Box::new(BooleanQuery::new(paths)))
        })
        .collect();
    Box::new(BooleanQuery::new(clauses))
}

/// Dictionaries far above the former whole-dictionary bound (32 MiB at about
/// 36 bytes a value for two words) must not force multiword queries onto
/// the exact path: memory is charged only for values matching records hold.
#[tokio::test]
async fn multiword_queries_keep_fast_keys_past_the_whole_dictionary_bound() {
    use std::sync::Arc;
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let paths: Vec<String> = vec!["title".into(), "subtitle".into(), "body".into()];
    let settings = IndexSettings {
        searchable_attributes: Some(paths.clone()),
        ..Default::default()
    };
    settings
        .save(temp.path().join("ranked/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ranked");
    let index = manager.get_or_load("ranked").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(4, 400_000_000)
        .unwrap();
    // 3 x 330k unique whole values: past 932k, the former bound.
    let records = 330_000;
    for i in 0..records {
        let cobalt = if i % 1100 == 7 { " cobalt" } else { "" };
        let harbor = if i % 2200 == 7 || i % 3300 == 8 {
            " harbor"
        } else {
            ""
        };
        let body = json!({
            "objectID": format!("r{i:06}"),
            "title": format!("t{i}{cobalt}"),
            "subtitle": format!("s{i}{harbor}"),
            "body": format!("b{i}"),
        });
        let doc = Document::from_json(&body).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % 110_000 == 109_999 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert!(searcher.segment_readers().len() > 1);
    let values: usize = searcher
        .segment_readers()
        .iter()
        .flat_map(|reader| {
            paths.iter().map(move |path| {
                reader
                    .fast_fields()
                    .str(&format!("_json_filter.{path}"))
                    .unwrap()
                    .map_or(0, |column| column.num_terms())
            })
        })
        .sum();
    assert!(values > 932_067, "only {values} dictionary values");
    let plan = Arc::new(
        super::GlobalRankingPlan::basic("cobalt harbor", &paths, Some(&settings))
            .with_column_cache(Arc::clone(&index.ranking_columns)),
    );
    let query = text_query(&index, &["cobalt", "harbor"]);
    let (expected, fast) = reference_and_fast(&index, plan, query.as_ref(), 20);
    assert!(expected.len() > 1, "{expected:?}");
    assert_eq!(
        fast.expect("a two-word query must keep fast keys"),
        expected
    );
    // End to end, the exact path would decode every matching record.
    let before = index.converter().decoded_document_count();
    let result = manager
        .search_with_options(
            "ranked",
            "cobalt harbor",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        result.total,
        searcher
            .search(query.as_ref(), &tantivy::collector::Count)
            .unwrap()
    );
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
        decoded <= result.total.min(50) * 2,
        "decoded {decoded} records for {} matches",
        result.total
    );
}

/// Matching records are ranked in fixed batches with a bounded value memo.
/// Order must equal the complete ranker across batch edges, over values
/// shared between batches, in a last partial batch, and after the memo is
/// emptied, on dictionaries of several thousand values per column.
#[tokio::test]
async fn batched_ranking_matches_the_complete_ranker_across_batch_edges() {
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::{Rng, SeedableRng};
    use std::sync::Arc;
    const WORDS: &[&str] = &[
        "anchor",
        "anchors",
        "ancor",
        "cobalt",
        "harbor",
        "harbour",
        "lighthouse",
        "sea",
        "see",
        "marine",
        "ocean",
        "tide",
        "tides",
        "wave",
        "an",
        "a",
    ];
    let mut rng = StdRng::seed_from_u64(91);
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let index = manager.get_or_load("ranked").unwrap();
    let paths: Vec<String> = vec!["title".into(), "subtitle".into(), "body".into()];
    let settings = IndexSettings {
        searchable_attributes: Some(paths.clone()),
        ..Default::default()
    };
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let id_field = index.inner().schema().get_field("_id").unwrap();
    let words = |rng: &mut StdRng, count: usize| {
        (0..count)
            .map(|_| *WORDS.choose(rng).unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    };
    // 25 subtitles are shared by every batch; titles and bodies are unique.
    let shared: Vec<String> = (0..25).map(|_| words(&mut rng, 2)).collect();
    let records = 6_150;
    for i in 0..records {
        let count = rng.gen_range(1..=4);
        let body = json!({
            "objectID": format!("r{i:05}"),
            "title": format!("{} n{i}", words(&mut rng, count)),
            "subtitle": shared.choose(&mut rng).unwrap(),
            "body": format!("{} m{i} {}", words(&mut rng, 3), words(&mut rng, 2)),
        });
        let doc = Document::from_json(&body).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i == 3_070 {
            writer.commit().unwrap();
        }
        if i % 97 == 5 {
            writer.delete_term(tantivy::Term::from_field_text(
                id_field,
                &format!("r{:05}", i / 2),
            ));
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let segments = index.reader().searcher().segment_readers().len();
    assert_eq!(segments, 2);
    let converter = index.converter();
    let clears_before = converter.rank_memo_clear_count();
    for (query, words) in [
        ("anchor", vec!["anchor"]),
        ("a", vec!["a"]),
        ("ancor", vec!["anchor"]),
        ("harbor tide", vec!["harbor", "tide"]),
        ("sea wave an", vec!["sea", "wave"]),
        ("lighthose", vec!["lighthouse"]),
    ] {
        let matching = text_query(&index, &words);
        for window in [7, 150] {
            let plan = Arc::new(
                super::GlobalRankingPlan::basic(query, &paths, Some(&settings))
                    .with_column_cache(Arc::clone(&index.ranking_columns)),
            );
            let (batches_before, _) = converter.rank_batch_counts();
            let (expected, fast) = reference_and_fast(&index, plan, matching.as_ref(), window);
            let (batches, largest) = converter.rank_batch_counts();
            assert_eq!(
                fast.expect("fast keys"),
                expected,
                "query={query} window={window}"
            );
            assert!(largest <= 64, "a batch held {largest} records");
            if query == "a" {
                assert!(
                    batches - batches_before > 2 * segments,
                    "query={query} ranked in {} batches",
                    batches - batches_before
                );
            }
        }
    }
    assert!(
        converter.rank_memo_clear_count() > clears_before,
        "no query reached the value memo bound"
    );
}

/// The shared column cache keeps nothing for segments the reader dropped,
/// whether a merge replaced them or their records were all deleted.
#[tokio::test]
async fn ranking_cache_keeps_no_columns_for_segments_the_reader_dropped() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(temp.path().join("ranked/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ranked");
    let index = manager.get_or_load("ranked").unwrap();
    let id_field = index.inner().schema().get_field("_id").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    for i in 0..300 {
        let doc = Document::from_json(
            &json!({"objectID": format!("r{i:03}"), "title": format!("anchor {i}")}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % 100 == 99 {
            writer.commit().unwrap();
        }
    }
    let search = || {
        manager
            .search_with_options(
                "ranked",
                "anchor",
                &SearchOptions {
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let assert_only_live = |when: &str| {
        let live: std::collections::HashSet<_> = index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .map(|reader| reader.segment_id())
            .collect();
        let cached = index.ranking_columns.cached_segment_ids();
        assert!(!cached.is_empty(), "{when}: nothing cached");
        assert!(
            cached.is_subset(&live),
            "{when}: cache holds {} segments, reader has {}",
            cached.len(),
            live.len()
        );
    };
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    assert_eq!(search().total, 300);
    // Every record of the second segment is deleted: no new segment appears.
    for i in 100..200 {
        writer.delete_term(tantivy::Term::from_field_text(
            id_field,
            &format!("r{i:03}"),
        ));
    }
    writer.commit().unwrap();
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 2);
    assert_eq!(search().total, 200);
    assert_only_live("after deleting a whole segment");
    let ids = index.inner().searchable_segment_ids().unwrap();
    writer.merge(&ids).wait().unwrap();
    writer.commit().unwrap();
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    assert_eq!(search().total, 200);
    assert_only_live("after a merge");
}

/// Ids are compared through `_id` fast-column ordinals: long ids that share
/// a long prefix must still order bytewise.
#[tokio::test]
async fn long_ids_sharing_a_prefix_keep_bytewise_order() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ranked").unwrap();
    let settings = IndexSettings {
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
    let prefix = "p".repeat(4_999);
    let mut ids: Vec<String> = ["b", "a", "c"]
        .iter()
        .map(|last| format!("{prefix}{last}"))
        .collect();
    ids.push("q".into());
    for (i, id) in ids.iter().enumerate() {
        let doc = Document::from_json(&json!({"objectID": id, "title": "anchor"})).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i == 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let result = manager
        .search_with_options(
            "ranked",
            "anchor",
            &SearchOptions {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
    // Every text rank ties: the greatest id comes first.
    ids.sort();
    ids.reverse();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        ids
    );
    // That order must come from the fast keys' `_id` ordinals, not from the
    // exact collector's decoded strings.
    let paths: Vec<String> = vec!["title".into()];
    let plan = std::sync::Arc::new(
        super::GlobalRankingPlan::basic("anchor", &paths, Some(&settings))
            .with_column_cache(std::sync::Arc::clone(&index.ranking_columns)),
    );
    let (expected, fast) =
        reference_and_fast(&index, plan, text_query(&index, &["anchor"]).as_ref(), 10);
    assert_eq!(expected, ids);
    assert_eq!(
        fast.as_deref(),
        Some(ids.as_slice()),
        "long shared-prefix ids must take the fast path and keep byte order"
    );
}

/// `FastRankingComputer::prepare` behind the plan-only checks of
/// `ranking_route`, as the executor applies them.
fn prepare_fast(
    plan: std::sync::Arc<super::GlobalRankingPlan>,
    searcher: &tantivy::Searcher,
    converter: &std::sync::Arc<crate::index::document::DocumentConverter>,
    schema: &tantivy::schema::Schema,
) -> tantivy::Result<Option<super::FastRankingComputer>> {
    let request = super::RouteRequest {
        window: 1,
        facets: false,
        all_matches: false,
        grouped: false,
    };
    if let super::Route::Collector(_) = super::ranking_route(&plan, request) {
        return Ok(None);
    }
    Ok(super::FastRankingComputer::prepare(plan, searcher, converter, schema, None)?.ok())
}
