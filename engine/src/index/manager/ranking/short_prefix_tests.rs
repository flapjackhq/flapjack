//! Dictionary planning work is independent of the number of longer words.
use super::*;
use crate::index::manager::ranking::tagged_route::CAPTURE;
use crate::index::manager::ranking::tagged_route_tests::{fixture, ids, routed};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalog_work_cannot_make_another_index_skip_its_rank_wait() {
    use crate::index::manager::ranking::prepared::{hold_static_rank_builds_for_test, BuildPool};
    use crate::index::manager::ranking::static_ranks_tests::WAIT;
    let temp = tempfile::tempdir().unwrap();
    let settings = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    for name in ["catalog_busy", "arrays_needed"] {
        let path = temp.path().join(name);
        let index = crate::index::Index::create_in_dir(&path).unwrap();
        settings.save(path.join("settings.json")).unwrap();
        let mut writer = index.writer().unwrap();
        for (id, pop) in [("one", 1), ("two", 2)] {
            let document = crate::types::Document::from_json(
                &json!({"objectID":id,"title":"anchor","pop":pop}),
            )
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
    let pool = BuildPool::new(1);
    let manager = Arc::new(crate::IndexManager::new(temp.path()));
    let holder = Arc::new(crate::index::Index::open(temp.path().join("catalog_busy")).unwrap());
    let other = Arc::new(crate::index::Index::open(temp.path().join("arrays_needed")).unwrap());
    for (name, index) in [("catalog_busy", &holder), ("arrays_needed", &other)] {
        index.ranking_columns.use_build_pool(Arc::clone(&pool));
        manager.loaded.insert(name.into(), Arc::clone(index));
    }
    let catalogs = hold_static_rank_builds_for_test("short-prefix:catalog_busy");
    holder.unbuilt_ranks().spawn();
    assert!(
        catalogs.wait_reached(WAIT),
        "the catalog job must be running"
    );
    // Start the competing build after the holder's array phase has ended;
    // this fixture must measure a held catalog, not the end of an array pass.
    let deadline = std::time::Instant::now() + WAIT;
    while pool.snapshot().0 != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(pool.snapshot().0, 0, "the held catalog kept an array slot");
    let arrays = hold_static_rank_builds_for_test("arrays_needed");
    other.unbuilt_ranks().spawn();
    let before = other.ranking_columns.lookups_slept();
    let query_manager = Arc::clone(&manager);
    let query = std::thread::spawn(move || {
        query_manager
            .search_with_options(
                "arrays_needed",
                "anchor",
                &SearchOptions {
                    // Release is ordered by the counted sleep below, not by
                    // the product's 1.5s bound on a loaded test runner (#403).
                    arrived: Some(
                        std::time::Instant::now() + WAIT
                            - crate::index::manager::ranking::RANK_WAIT,
                    ),
                    limit: 2,
                    ..Default::default()
                },
            )
            .unwrap()
    });
    let deadline = std::time::Instant::now() + WAIT;
    while other.ranking_columns.lookups_slept() == before
        && !query.is_finished()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let waited = other.ranking_columns.lookups_slept() > before;
    drop(arrays);
    let answer = query.join().unwrap();
    // The other index must answer while the catalog is still held.
    drop(catalogs);
    assert!(
        waited,
        "catalog work made another index give up its rank-array wait"
    );
    assert!(
        routed(&answer),
        "the waiting search must use the tag fast route"
    );
    assert_eq!(ids(&answer), ["two", "one"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn facet_rebuild_publishes_without_waiting_for_its_catalog() {
    use crate::index::manager::ranking::prepared::{hold_static_rank_builds_for_test, BuildPool};
    use crate::index::manager::ranking::static_ranks_tests::{stored_index, WAIT};
    let temp = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(temp.path());
    manager.create_tenant("catalog_rebuild").unwrap();
    let document = crate::types::Document::from_json(
        &json!({"objectID":"one","title":"abacus","brand":"Acme"}),
    )
    .unwrap();
    manager
        .add_documents_sync("catalog_rebuild", vec![document])
        .await
        .unwrap();
    // The hold must belong to the rebuild's new segment, not this write.
    let index = manager.get_or_load("catalog_rebuild").unwrap();
    wait_for_catalogs(&index);
    // Keep the settings invalidation's background rank pass queued, so it
    // cannot claim the catalog first and hide an inline writer-side build.
    stored_index(
        temp.path(),
        "catalog_slot_blocker",
        &IndexSettings::default(),
        &[vec![json!({"objectID":"one","title":"anchor"})]],
    )
    .await;
    let blocker = crate::index::Index::open(temp.path().join("catalog_slot_blocker")).unwrap();
    let pool = BuildPool::new(1);
    blocker.ranking_columns.use_build_pool(Arc::clone(&pool));
    index.ranking_columns.use_build_pool(pool);
    let blocked = hold_static_rank_builds_for_test("catalog_slot_blocker");
    blocker.unbuilt_ranks().spawn();
    assert!(blocked.wait_reached(WAIT), "the rank slot must be occupied");
    let hold = hold_static_rank_builds_for_test("short-prefix:catalog_rebuild");
    let task = manager
        .rebuild_facets(
            "catalog_rebuild",
            IndexSettings {
                attributes_for_faceting: vec!["brand".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let reached = hold.wait_reached(WAIT);
    let completed = tokio::time::timeout(WAIT, manager.wait_for_facet_rebuild(&task.id)).await;
    drop(hold);
    drop(blocked);
    // Always let the worker finish, including on the intended failing version.
    tokio::time::timeout(WAIT, manager.wait_for_facet_rebuild(&task.id))
        .await
        .unwrap()
        .unwrap();
    assert!(
        reached,
        "the rebuilt segment must request catalog preparation"
    );
    assert!(
        completed.is_ok(),
        "facet settings waited for catalog preparation on the write queue"
    );
    completed.unwrap().unwrap();
    assert!(manager
        .get_document("catalog_rebuild", "one")
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn held_catalog_does_not_delay_arrays_or_the_writer() {
    use crate::index::manager::ranking::prepared::hold_static_rank_builds_for_test;
    use crate::index::manager::ranking::static_ranks_tests::{stored_index, WAIT};
    let temp = tempfile::TempDir::new().unwrap();
    stored_index(
        temp.path(),
        "prefix_hold",
        &IndexSettings::default(),
        &[vec![json!({"objectID":"a", "title":"abacus"})]],
    )
    .await;
    let manager = crate::IndexManager::new(temp.path());
    let hold = hold_static_rank_builds_for_test("short-prefix:prefix_hold");
    let index = manager.get_or_load("prefix_hold").unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let worker = Arc::clone(&index);
    let thread = std::thread::spawn(move || {
        worker.unbuilt_ranks().build_own(1);
        sent.send(()).unwrap();
    });
    assert!(hold.wait_reached(WAIT), "catalog never reached its hold");
    assert!(
        index.ranking_columns.ready_for_test(&[], index.reader()),
        "catalog work delayed publishing objectID arrays"
    );
    received
        .recv_timeout(WAIT)
        .expect("writer waited for the held catalog");
    // A second commit preparation may not wait on the catalog claim either.
    index.unbuilt_ranks().build_own(1);
    drop(hold);
    thread.join().unwrap();
    wait_for_catalogs(&index);
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let result = manager
        .search_with_options(
            "prefix_hold",
            "a",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(routed(&result));
    assert_eq!(ids(&result), ["a"]);
    let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
    assert_eq!(
        captured[0].0[0]
            .counters
            .dictionary_scan_terms
            .load(Ordering::Relaxed),
        0,
        "background-built segment scanned instead of using its catalog"
    );
}

fn wait_for_catalogs(index: &crate::index::Index) {
    let deadline =
        std::time::Instant::now() + crate::index::manager::ranking::static_ranks_tests::WAIT;
    while index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .any(|segment| {
            index
                .ranking_columns
                .short_prefixes(segment.segment_id())
                .is_none()
        })
    {
        assert!(
            std::time::Instant::now() < deadline,
            "catalog not built in background"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[tokio::test]
async fn short_prefix_planning_does_not_walk_fifty_thousand_words() {
    let (_tmp, manager) = fixture(
        IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            ..Default::default()
        },
        (0..50_000)
            .map(|i| json!({"objectID":format!("r{i:05}"),"title":format!("anchor ab{i:05}")}))
            .collect(),
    )
    .await;
    let index = manager.get_or_load("t").unwrap();
    index.unbuilt_ranks().build();
    wait_for_catalogs(&index);
    let cold_visits: u64 = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .map(|segment| {
            index
                .ranking_columns
                .short_prefixes(segment.segment_id())
                .unwrap()
                .visited
        })
        .sum();
    eprintln!("cold prefix catalog: {cold_visits} dictionary terms visited once");
    let segments = index.reader().searcher().segment_readers().len() as u64;
    assert!(
        cold_visits <= 16 * segments,
        "catalog build visited {cold_visits} terms; it must skip longer words"
    );
    for query in ["a", "ab"] {
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let result = manager
            .search_with_options(
                "t",
                query,
                &SearchOptions {
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
        assert!(routed(&result));
        assert_eq!(result.total, 50_000);
        assert_eq!(
            ids(&result),
            (49_990..50_000)
                .rev()
                .map(|i| format!("r{i:05}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(captured.len(), 1);
        let state = &captured[0].0[0];
        let visits = state.counters.dictionary_terms.load(Ordering::Relaxed);
        let segments = index.reader().searcher().segment_readers().len() as u64;
        let bound = 4 * state.spec.paths.len() as u64 * segments;
        eprintln!("short prefix plan {query}: {visits} dictionary terms visited, bound {bound}");
        assert!(visits <= bound, "planned {visits} dictionary terms, bound {bound}; longer vocabulary must not be walked per request");
    }
}

#[tokio::test]
async fn cached_prefix_tags_equal_the_original_scan_and_see_commits() {
    let (_tmp, manager) = fixture(
        IndexSettings {
            searchable_attributes: Some(vec!["title".into(), "body".into()]),
            ranking: Some(vec!["desc(priority)".into()]),
            ..Default::default()
        },
        vec![
            json!({"objectID":"a", "priority":5, "title":"a", "body":"anchor"}),
            json!({"objectID":"b", "priority":4, "title":"ab", "body":"blue abacus"}),
            json!({"objectID":"c", "priority":3, "title":"anchor abacus", "body":"aβeta"}),
            json!({"objectID":"d", "priority":2, "title":"blue apricot", "body":"azure"}),
            json!({"objectID":"e", "priority":1, "title":"other", "body":"none"}),
        ],
    )
    .await;
    let index = manager.get_or_load("t").unwrap();
    index.unbuilt_ranks().build();
    wait_for_catalogs(&index);
    let searcher = index.reader().searcher();
    let before: Vec<_> = searcher
        .segment_readers()
        .iter()
        .map(|segment| {
            let catalog = index
                .ranking_columns
                .short_prefixes(segment.segment_id())
                .unwrap();
            (segment.segment_id(), Arc::downgrade(&catalog))
        })
        .collect();
    // Re-preparing existing segments must not rebuild their catalogs.
    index.unbuilt_ranks().build();
    for (id, original) in &before {
        assert!(Arc::ptr_eq(
            &original.upgrade().unwrap(),
            &index.ranking_columns.short_prefixes(*id).unwrap()
        ));
    }
    for query in ["a", "ab"] {
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let result = manager
            .search_with_options(
                "t",
                query,
                &SearchOptions {
                    limit: 20,
                    ..Default::default()
                },
            )
            .unwrap();
        let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
        assert!(routed(&result));
        let state = &captured[0].0[0];
        // Explicitly omit the catalog: the old range remains the pre-ready path.
        let old = TagState::new(state.spec.clone(), state.config);
        old.plan(&searcher).unwrap();
        for segment in searcher.segment_readers() {
            let cached = state.segment(segment).unwrap();
            let original = old.segment(segment).unwrap();
            for doc in segment.doc_ids_alive() {
                assert_eq!(
                    cached.get(doc),
                    original.get(doc),
                    "query={query} doc={doc}"
                );
            }
        }
        assert_eq!(
            ids(&result),
            if query == "a" {
                vec!["a", "b", "c", "d"]
            } else {
                vec!["b", "c"]
            }
        );
    }
    // The multiword route must keep its established full result order too.
    let two = manager
        .search_with_options(
            "t",
            "blue a",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ids(&two), vec!["b", "d"]);
    manager
        .add_documents_sync(
            "t",
            vec![
                crate::types::Document::from_json(&json!({"objectID":"new", "title":"aardvark"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    // No priming search or manual rebuild before this next search.
    let next = manager
        .search_with_options(
            "t",
            "a",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(ids(&next).contains(&"new".to_owned()));
    assert_eq!(next.total, 5);
    drop(searcher);
    manager.compact_index_sync("t").await.unwrap();
    wait_for_catalogs(&index);
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let merged = manager
        .search_with_options(
            "t",
            "a",
            &SearchOptions {
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(merged.total, 5);
    assert_eq!(ids(&merged), vec!["a", "b", "c", "d", "new"]);
    let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
    assert!(routed(&merged));
    assert_eq!(
        captured[0].0[0]
            .counters
            .dictionary_scan_terms
            .load(Ordering::Relaxed),
        0,
        "merged segment scanned instead of using its catalog"
    );
    for (id, old) in before {
        assert!(
            index.ranking_columns.short_prefixes(id).is_none(),
            "merged-away cache entry remains"
        );
        assert!(old.upgrade().is_none(), "merged-away catalog is retained");
    }
}

#[tokio::test]
async fn prefix_catalog_respects_the_existing_memory_admission() {
    let (_tmp, manager) = fixture(
        IndexSettings::default(),
        vec![json!({"objectID":"a", "title":"abacus"})],
    )
    .await;
    let index = manager.get_or_load("t").unwrap();
    let searcher = index.reader().searcher();
    let budget = crate::MemoryObserver::new_with_config(80, 90, 1);
    assert!(
        ShortPrefixes::build(&searcher.segment_readers()[0], &budget)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn every_catalog_list_equals_the_dictionary_and_multiword_positions_survive() {
    let (_tmp, manager) = fixture(
        IndexSettings { searchable_attributes: Some(vec!["title".into(), "nested.body".into()]), ..Default::default() },
        vec![
            json!({"objectID":"near", "title":"blue abacus", "nested":{"body":"azure βeta"}}),
            json!({"objectID":"far", "title":"blue zero zero apricot", "nested":{"body":"bravo γamma"}}),
            json!({"objectID":"reverse", "title":"anchor blue", "nested":{"body":"éclair elephant"}}),
            json!({"objectID":"alone", "title":"abacus", "nested":{"body":"zebra"}}),
        ].into_iter().chain((0..60).map(|i| json!({"objectID":format!("filler{i:02}"), "title":"blue zero zero zero zero abacus"}))).collect(),
    ).await;
    let index = manager.get_or_load("t").unwrap();
    index.unbuilt_ranks().build();
    wait_for_catalogs(&index);
    let searcher = index.reader().searcher();
    for segment in searcher.segment_readers() {
        let catalog = index
            .ranking_columns
            .short_prefixes(segment.segment_id())
            .unwrap();
        let field = segment.schema().get_field("_json_search").unwrap();
        let inverted = segment.inverted_index(field).unwrap();
        let mut stream = inverted.terms().stream().unwrap();
        let mut expected: HashMap<Vec<u8>, Vec<(Vec<u8>, TermInfo)>> = HashMap::new();
        while stream.advance() {
            let key = stream.key();
            let Some(end) = key.iter().rposition(|b| *b == 0) else {
                continue;
            };
            let Some(text) = key[end + 1..]
                .strip_prefix(b"s")
                .and_then(|s| std::str::from_utf8(s).ok())
            else {
                continue;
            };
            let chars = text.chars().collect::<Vec<_>>();
            if chars.len() == 2 {
                expected
                    .entry(key[..end + 2 + chars[0].len_utf8()].to_vec())
                    .or_default()
                    .push((key.to_vec(), stream.value().clone()));
            }
        }
        assert_eq!(
            catalog.lists, expected,
            "every path and first letter must have all its lists"
        );
    }
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let result = manager
        .search_with_options(
            "t",
            "blue a",
            &SearchOptions {
                limit: 3,
                ..Default::default()
            },
        )
        .unwrap();
    let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
    assert!(routed(&result), "{:?}", result.tag_report);
    // Proximity is unordered: these two adjacent pairs tie, then objectID
    // puts reverse first. The stored-record ranker below pins this too.
    assert_eq!(ids(&result), vec!["reverse", "near", "far"]);
    let states = &captured.last().unwrap().0;
    assert_eq!(states.len(), 2);
    let last = &states[1];
    assert!(
        last.prefix_cache.is_some(),
        "multiword route omitted the catalog"
    );
    let old = TagState::new(last.spec.clone(), last.config);
    old.plan(&searcher).unwrap();
    assert!(
        old.counters.dictionary_terms.load(Ordering::Relaxed)
            > last.counters.dictionary_terms.load(Ordering::Relaxed)
    );
    for segment in searcher.segment_readers() {
        let cached_positions = last.positions(segment).unwrap();
        let scan_positions = old.positions(segment).unwrap();
        let keys = |positions: &[PositionList]| {
            let mut keys = positions
                .iter()
                .map(|p| {
                    (
                        p.path,
                        p.on_search,
                        p.info.postings_range.start,
                        p.info.positions_range.start,
                    )
                })
                .collect::<Vec<_>>();
            keys.sort_unstable();
            keys
        };
        assert_eq!(keys(&cached_positions), keys(&scan_positions));
        let cached = last.segment(segment).unwrap();
        let scan = old.segment(segment).unwrap();
        for doc in segment.doc_ids_alive() {
            assert_eq!(cached.get(doc), scan.get(doc));
        }
    }
    let old = manager
        .search_with_options(
            "t",
            "blue a",
            &SearchOptions {
                limit: 3,
                requires_todays_ranking: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ids(&old), vec!["reverse", "near", "far"]);
    assert_eq!(
        ids(&result),
        ids(&old),
        "catalog route changed proximity order"
    );
}
