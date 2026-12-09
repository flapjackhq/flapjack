//! The prepared facet table answers the empty query's facets without
//! counting, with exactly today's counts, and only for the segments and
//! deletes it was built on. Today's answer is the same request with the
//! table dropped.
use super::prepared::facet_table::{build_for_test, Caps};
use super::prepared::hold_static_rank_builds_for_test;
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{Document, FacetRequest, SearchResult};
use crate::IndexManager;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

struct Fixture {
    tenant: String,
    manager: Arc<IndexManager>,
    index: Arc<crate::index::Index>,
    settings: IndexSettings,
    writer: tantivy::IndexWriter,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let settings = IndexSettings {
            attributes_for_faceting: [
                "brand",
                "color",
                "price",
                "path",
                "cat.lvl0",
                "cat.lvl1",
                "filterOnly(sku)",
            ]
            .map(String::from)
            .to_vec(),
            ..Default::default()
        };
        let temp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(temp.path());
        let tenant = format!("facet-native-{}", uuid::Uuid::new_v4());
        manager.create_tenant(&tenant).unwrap();
        settings
            .save(temp.path().join(&tenant).join("settings.json"))
            .unwrap();
        manager.invalidate_settings_cache(&tenant);
        let index = manager.get_or_load(&tenant).unwrap();
        let writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        Self {
            tenant,
            _temp: temp,
            manager,
            index,
            settings,
            writer,
        }
    }

    /// One commit, so one segment, per call; the reload queues the table.
    fn commit(&mut self, records: &[Value]) {
        for body in records {
            let doc = Document::from_json(body).unwrap();
            self.writer
                .add_document(
                    self.index
                        .converter()
                        .to_tantivy(&doc, Some(&self.settings))
                        .unwrap(),
                )
                .unwrap();
        }
        self.writer.commit().unwrap();
        self.index.reload().unwrap().build();
    }

    fn delete(&mut self, ids: &[&str]) {
        let id_field = self.index.inner().schema().get_field("_id").unwrap();
        for id in ids {
            self.writer
                .delete_term(tantivy::Term::from_field_text(id_field, id));
        }
        self.writer.commit().unwrap();
        self.index.reload().unwrap().build();
    }

    fn wait_for_table(&self) {
        assert!(
            self.manager.wait_for_facet_table_for_test(&self.tenant),
            "no facet table was built for the current segments"
        );
    }

    /// The search as HTTP makes it (an application id is always set), and
    /// the facet passes it ran on this thread.
    fn search(&self, facets: &[&str], opts: SearchOptions<'_>) -> (SearchResult, u64) {
        let requests: Vec<FacetRequest> = facets
            .iter()
            .map(|field| FacetRequest {
                field: field.to_string(),
                path: format!("/{field}"),
                value_query: None,
            })
            .collect();
        self.manager.facet_cache.clear();
        let before = self.manager.facet_collection_calls_for_test(&self.tenant);
        let result = self
            .manager
            .search_with_options(
                &self.tenant,
                "",
                &SearchOptions {
                    facets: Some(&requests),
                    dictionary_application_id: Some("app"),
                    ..opts
                },
            )
            .unwrap();
        (
            result,
            self.manager.facet_collection_calls_for_test(&self.tenant) - before,
        )
    }

    /// The same search with no table: today's path.
    fn today(&self, facets: &[&str], opts: SearchOptions<'_>) -> SearchResult {
        let cache = &self.index.ranking_columns;
        let held = cache.held_facet_table_for_test();
        cache.replace_facet_table_for_test(None);
        let (result, passes) = self.search(facets, opts);
        cache.replace_facet_table_for_test(held);
        assert!(passes > 0, "today's path counts");
        result
    }
}

fn record(id: &str, brand: &str, color: Value, price: f64) -> Value {
    json!({"objectID": id, "title": "item", "brand": brand, "color": color, "price": price,
           "sku": format!("sku-{id}")})
}

/// Facets, stats, nbHits, value completeness and the page, as comparable values.
fn answer(result: &SearchResult) -> Value {
    let mut facets: Vec<_> = result
        .facets
        .iter()
        .map(|(field, values)| {
            let values: Vec<_> = values.iter().map(|v| json!([v.path, v.count])).collect();
            json!([field, values])
        })
        .collect();
    facets.sort_by_key(|v| v.to_string());
    let mut stats: Vec<_> = result
        .facets_stats
        .iter()
        .map(|(field, s)| json!([field, s.min, s.max, s.avg, s.sum]))
        .collect();
    stats.sort_by_key(|v| v.to_string());
    let page: Vec<_> = result
        .documents
        .iter()
        .map(|d| json!([d.document.id, d.score]))
        .collect();
    json!({"facets": facets, "stats": stats, "total": result.total,
           "every_value": result.exhaustive_facet_values,
           "facets_count": result.exhaustive_facets_count, "page": page})
}

fn counts(result: &SearchResult, field: &str) -> Vec<(String, u64)> {
    result.facets[field]
        .iter()
        .map(|v| (v.path.clone(), v.count))
        .collect()
}

fn three_segments(fx: &mut Fixture) {
    fx.commit(&[
        record("a1", "ikea", json!("red"), 10.0),
        record("a2", "ikea", json!("blue"), 20.0),
    ]);
    fx.commit(&[
        record("b1", "acme", json!("red"), 30.5),
        record("b2", "ikea", json!(["red", "green"]), 40.0),
    ]);
    fx.commit(&[record("c1", "zed", json!("red"), 50.0)]);
    assert_eq!(fx.index.reader().searcher().segment_readers().len(), 3);
}

/// Design test 1: the empty query with facets, as HTTP sends it, counts
/// nothing on the search thread once the table is built, for a page and
/// for `hitsPerPage: 0`, and answers exactly what counting answers.
#[tokio::test]
async fn empty_query_facets_read_the_table_across_segments() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    fx.wait_for_table();
    let facets = ["brand", "color", "price"];
    for limit in [20, 0] {
        let opts = SearchOptions {
            limit,
            ..Default::default()
        };
        let (served, passes) = fx.search(&facets, opts);
        assert_eq!(passes, 0, "limit {limit}: the search counted facets");
        assert_eq!(
            answer(&served),
            answer(&fx.today(&facets, opts)),
            "limit {limit}"
        );
        assert_eq!(served.total, 5);
        assert_eq!(
            counts(&served, "brand"),
            [("ikea".into(), 3), ("acme".into(), 1), ("zed".into(), 1)]
        );
    }
    assert_eq!(fx.manager.facet_table_reads_for_test(&fx.tenant), 2);
}

/// Design test 2: deletes in one segment, no merge. The table is rebuilt
/// for the new delete stamp and counts only live records.
#[tokio::test]
async fn table_counts_follow_deletes_without_a_merge() {
    let mut fx = Fixture::new();
    let ikea: Vec<Value> = (0..6)
        .map(|i| record(&format!("i{i}"), "ikea", json!("red"), i as f64))
        .collect();
    fx.commit(&ikea);
    fx.commit(&[record("x1", "acme", json!("blue"), 1.0)]);
    fx.wait_for_table();
    fx.delete(&["i0", "i2", "i4"]);
    fx.wait_for_table();
    let (served, passes) = fx.search(&["brand", "price"], SearchOptions::default());
    assert_eq!(passes, 0);
    assert_eq!(
        answer(&served),
        answer(&fx.today(&["brand", "price"], SearchOptions::default()))
    );
    assert_eq!(
        counts(&served, "brand"),
        [("ikea".into(), 3), ("acme".into(), 1)]
    );
    assert_eq!(served.total, 4);
}

/// Design tests 3 and 4: after a commit, while the new table is held in its
/// build, the search neither waits nor builds: it counts the new data
/// itself. Old counts are never served.
#[tokio::test]
async fn commit_is_counted_until_its_table_is_built() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    fx.wait_for_table();
    let built = fx.index.ranking_columns.facet_tables_built();
    let hold = hold_static_rank_builds_for_test(&format!("facet-table:{}", fx.tenant));
    fx.commit(&[record("d1", "new", json!("red"), 60.0)]);
    assert!(hold.wait_reached(Duration::from_secs(20)));
    let (served, passes) = fx.search(&["brand"], SearchOptions::default());
    assert!(passes > 0, "the old table answered new data");
    assert!(counts(&served, "brand").contains(&("new".into(), 1)));
    assert_eq!(served.total, 6);
    assert_eq!(fx.index.ranking_columns.facet_tables_built(), built);
    drop(hold);
    fx.wait_for_table();
    let (served, passes) = fx.search(&["brand"], SearchOptions::default());
    assert_eq!(passes, 0);
    assert!(counts(&served, "brand").contains(&("new".into(), 1)));
}

fn search_snapshot(
    fx: &Fixture,
    searcher: tantivy::Searcher,
    opts: &SearchOptions<'_>,
) -> SearchResult {
    use crate::index::manager::search_phases;
    let mut resolved = fx
        .manager
        .resolve_search_settings(&fx.tenant, None)
        .unwrap();
    resolved.searcher = searcher;
    let preprocessed =
        search_phases::preprocess_query(&fx.tenant, &resolved.settings, "", opts, None);
    let prepared = search_phases::prepare_search_filters(
        &fx.manager,
        &fx.tenant,
        "",
        &resolved,
        &preprocessed,
        opts,
    )
    .unwrap();
    search_phases::execute_search_query(
        &fx.manager,
        &fx.tenant,
        "",
        &resolved,
        &preprocessed,
        &prepared,
        opts,
    )
    .unwrap()
}

/// A request still holding the searcher from before a commit never reads the
/// table built after it: it counts its own segments.
#[tokio::test]
async fn older_searcher_never_reads_a_newer_table() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    fx.wait_for_table();
    let older = fx.index.reader().searcher();
    fx.commit(&[record("d1", "new", json!("red"), 60.0)]);
    fx.wait_for_table();
    let requests = vec![FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    let opts = SearchOptions {
        facets: Some(&requests),
        dictionary_application_id: Some("app"),
        ..Default::default()
    };
    fx.manager.facet_cache.clear();
    let before = fx.manager.facet_collection_calls_for_test(&fx.tenant);
    let result = search_snapshot(&fx, older, &opts);
    assert!(fx.manager.facet_collection_calls_for_test(&fx.tenant) > before);
    assert_eq!(
        counts(&result, "brand"),
        [("ikea".into(), 3), ("acme".into(), 1), ("zed".into(), 1)]
    );
    assert_eq!(result.total, 5);
}

/// Tantivy's generation id restarts for every new reader. A table built on
/// other data under the same generation id (an index replaced under the
/// same name) is never read: the key is the segments, not the id.
#[tokio::test]
async fn table_of_other_data_with_the_same_generation_id_is_never_read() {
    let mut other = Fixture::new();
    other.commit(&[record("o1", "other", json!("red"), 1.0)]);
    other.wait_for_table();
    let mut fx = Fixture::new();
    fx.commit(&[record("a1", "ikea", json!("red"), 1.0)]);
    fx.wait_for_table();
    assert_eq!(
        other.index.reader().searcher().generation().generation_id(),
        fx.index.reader().searcher().generation().generation_id(),
        "the two readers must share a generation id for this test to mean anything"
    );
    let foreign = other.index.ranking_columns.held_facet_table_for_test();
    fx.index
        .ranking_columns
        .replace_facet_table_for_test(foreign);
    let (served, passes) = fx.search(&["brand"], SearchOptions::default());
    assert!(passes > 0);
    assert_eq!(counts(&served, "brand"), [("ikea".into(), 1)]);
}

/// Design test 6 and review WEAK 8: an attribute with more values than the
/// table keeps answers its top values in today's order, says not every value
/// was returned, and its stats cover every value, not only those kept.
#[tokio::test]
async fn stats_and_top_values_match_today_past_a_thousand_values() {
    let mut fx = Fixture::new();
    let records: Vec<Value> = (0..1_500)
        .map(|i| {
            record(
                &format!("r{i}"),
                &format!("b{}", i % 7),
                json!("red"),
                i as f64,
            )
        })
        .collect();
    fx.commit(&records[..700]);
    fx.commit(&records[700..]);
    fx.wait_for_table();
    for max_values in [None, Some(1_000), Some(3)] {
        let opts = SearchOptions {
            max_values_per_facet: max_values,
            ..Default::default()
        };
        let (served, passes) = fx.search(&["price", "brand"], opts);
        assert_eq!(passes, 0, "{max_values:?}");
        let today = fx.today(&["price", "brand"], opts);
        assert!(served.exhaustive_facets_count, "returned counts are exact");
        assert_eq!(answer(&served), answer(&today), "{max_values:?}");
        assert!(!served.exhaustive_facet_values);
        let stats = &served.facets_stats["price"];
        assert_eq!(
            (stats.min, stats.max, stats.sum),
            (0.0, 1499.0, 1_124_250.0)
        );
    }
}

/// Design test 5: multi-valued records count once per value, and values
/// holding `/` and hierarchical `lvlN` objects collapse as today.
#[tokio::test]
async fn multi_valued_and_nested_values_match_today() {
    let mut fx = Fixture::new();
    fx.commit(&[
        json!({"objectID": "m1", "color": ["red", "red", "blue"], "path": "a/b/c",
               "cat": {"lvl0": "Home", "lvl1": "Home > Kitchen"}}),
        json!({"objectID": "m2", "color": ["blue"], "path": "a/x",
               "cat": {"lvl0": "Home", "lvl1": "Home > Bath"}}),
    ]);
    fx.commit(&[
        json!({"objectID": "m3", "color": "green", "path": "b", "cat": {"lvl0": "Garden"}}),
    ]);
    fx.wait_for_table();
    let facets = ["color", "path", "cat.lvl0", "cat.lvl1"];
    let (served, passes) = fx.search(&facets, SearchOptions::default());
    assert_eq!(passes, 0);
    assert_eq!(
        answer(&served),
        answer(&fx.today(&facets, SearchOptions::default()))
    );
    assert_eq!(
        counts(&served, "color"),
        [("blue".into(), 2), ("green".into(), 1), ("red".into(), 1)]
    );
}

/// The caps leave attributes out, never shorten or change one: an attribute
/// over the distinct cap or past the byte cap is absent, the others whole.
#[tokio::test]
async fn caps_leave_attributes_out_whole() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    let searcher = fx.index.reader().searcher();
    let table = build_for_test(
        &searcher,
        &["brand", "color", "sku"],
        Caps {
            distinct: 3,
            ..Caps::SERVER
        },
    );
    assert!(table.attribute("sku").is_none(), "5 skus, cap 3");
    assert_eq!(table.attribute("brand").unwrap().distinct, 3);
    assert_eq!(table.attribute("color").unwrap().top.len(), 3);
    let whole = build_for_test(&searcher, &["brand", "color"], Caps::SERVER);
    let small = build_for_test(
        &searcher,
        &["brand", "color"],
        Caps {
            bytes: whole.bytes() - 1,
            ..Caps::SERVER
        },
    );
    assert!(small.attribute("brand").is_some());
    assert!(small.attribute("color").is_none());
    assert!(small.bytes() < whole.bytes());
}

/// Truncating the retained top values must also release the discarded slots.
#[tokio::test]
async fn table_releases_capacity_above_its_retained_value_limit() {
    let mut fx = Fixture::new();
    let records: Vec<Value> = (0..3_000)
        .map(|i| record(&format!("r{i}"), &format!("b{i}"), json!("red"), i as f64))
        .collect();
    fx.commit(&records);
    let table = build_for_test(&fx.index.reader().searcher(), &["brand"], Caps::SERVER);
    let top = &table.attribute("brand").unwrap().top;
    assert_eq!(top.len(), 1_000);
    assert!(
        top.capacity() <= 1_000,
        "discarded value slots are still retained: {}",
        top.capacity()
    );
}

#[tokio::test]
async fn custom_ranked_page_and_scores_match_the_collector_after_deleting_the_top() {
    let mut fx = Fixture::new();
    fx.settings.custom_ranking = Some(vec!["desc(price)".into()]);
    fx.settings
        .save(fx._temp.path().join(&fx.tenant).join("settings.json"))
        .unwrap();
    fx.manager.invalidate_settings_cache(&fx.tenant);
    fx.commit(&[
        record("a", "acme", json!("red"), 10.0),
        record("b", "ikea", json!("blue"), 50.0),
        record("c", "acme", json!("red"), 30.0),
    ]);
    fx.commit(&[
        record("d", "zed", json!("green"), 40.0),
        record("e", "ikea", json!("blue"), 20.0),
    ]);
    fx.wait_for_table();
    for (deleted, expected) in [
        (false, vec!["b", "d", "c", "e", "a"]),
        (true, vec!["d", "c", "e", "a"]),
    ] {
        if deleted {
            fx.delete(&["b"]);
            fx.wait_for_table();
        }
        let opts = SearchOptions::with_limit(20);
        let (served, calls) = fx.search(&["brand", "price"], opts);
        assert_eq!(calls, 0);
        assert_eq!(
            answer(&served),
            answer(&fx.today(&["brand", "price"], opts))
        );
        let ids: Vec<_> = served
            .documents
            .iter()
            .map(|d| d.document.id.as_str())
            .collect();
        assert_eq!(ids, expected);
    }
}

/// An old in-flight request may fill its cache after write invalidation.
#[tokio::test]
async fn late_old_reader_cache_fill_cannot_replace_current_facet_counts() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    fx.wait_for_table();
    let older = fx.index.reader().searcher();
    fx.commit(&[record("d1", "ikea", json!("red"), 60.0)]);
    fx.wait_for_table();
    fx.manager.facet_cache.clear();
    let requests = [FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    let filter = crate::types::Filter::Equals {
        field: "brand".into(),
        value: crate::types::FieldValue::Text("ikea".into()),
    };
    let opts = SearchOptions {
        facets: Some(&requests),
        filter: Some(&filter),
        dictionary_application_id: Some("app"),
        ..Default::default()
    };
    let old = search_snapshot(&fx, older, &opts);
    assert_eq!(old.total, 3);
    assert_eq!(counts(&old, "brand"), [("ikea".into(), 3)]);
    assert!(
        !fx.manager.facet_cache.is_empty(),
        "the old request must really populate the cache"
    );
    let current = fx
        .manager
        .search_with_options(&fx.tenant, "", &opts)
        .unwrap();
    assert_eq!(
        current.total, 4,
        "an old reader's cache entry cannot answer a new reader"
    );
    assert_eq!(counts(&current, "brand"), [("ikea".into(), 4)]);
}

#[tokio::test]
async fn capped_build_stops_before_materializing_the_whole_attribute() {
    let mut fx = Fixture::new();
    fx.commit(
        &(0..1000)
            .map(|i| {
                record(
                    &format!("u{i}"),
                    &format!("brand-{i}"),
                    json!("red"),
                    i as f64,
                )
            })
            .collect::<Vec<_>>(),
    );
    let observer = crate::MemoryObserver::new();
    observer.set_pressure_override(Some(crate::PressureLevel::Normal));
    let (table, values) = super::prepared::facet_table::build_with_peak_probe_for_test(
        &fx.index.reader().searcher(),
        &["brand", "color"],
        Caps {
            distinct: 3,
            bytes: 1024 * 1024,
        },
        &observer,
    );
    assert!(table.attribute("brand").is_none());
    assert_eq!(table.attribute("color").unwrap().top[0].count, 1000);
    assert!(
        values <= 5,
        "bounded distinct cap explored {values} values, expected at most cap+1 plus color"
    );
}

#[tokio::test]
async fn retained_table_and_temporary_peak_are_charged_then_released() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    let observer = crate::MemoryObserver::new();
    observer.set_pressure_override(Some(crate::PressureLevel::Normal));
    let (table, _) = super::prepared::facet_table::build_with_peak_probe_for_test(
        &fx.index.reader().searcher(),
        &["brand"],
        Caps::SERVER,
        &observer,
    );
    assert!(
        observer.reserved_cache_bytes() > 0,
        "a live table must hold a memory charge"
    );
    assert_eq!(observer.reserved_cache_bytes(), table.bytes());
    assert!(
        observer.peak_reserved_cache_bytes() > observer.reserved_cache_bytes(),
        "the temporary build must reserve its peak before allocating"
    );
    drop(table);
    assert_eq!(observer.reserved_cache_bytes(), 0);
}

#[tokio::test]
async fn settings_change_does_not_serve_a_now_filter_only_attribute() {
    let mut fx = Fixture::new();
    three_segments(&mut fx);
    fx.wait_for_table();
    let held = fx
        .index
        .ranking_columns
        .held_facet_table_for_test()
        .unwrap();
    assert!(held.attribute("brand").is_some());
    assert!(held.attribute("sku").is_none());
    let hold = hold_static_rank_builds_for_test(&format!("facet-table:{}", fx.tenant));
    fx.settings.attributes_for_faceting = vec!["filterOnly(brand)".into(), "color".into()];
    fx.settings
        .save(fx._temp.path().join(&fx.tenant).join("settings.json"))
        .unwrap();
    fx.manager.invalidate_settings_cache(&fx.tenant);
    let (result, _) = fx.search(&["brand", "color"], SearchOptions::default());
    assert!(!result.facets.contains_key("brand"));
    assert!(!result.facets["color"].is_empty());
    fx.index.reload().unwrap().build();
    // The segments did not change: waiting for their table alone can
    // return the old settings table before this rebuild has even started.
    assert!(hold.wait_reached(Duration::from_secs(20)));
    drop(hold);
    fx.wait_for_table();
    let held = fx
        .index
        .ranking_columns
        .held_facet_table_for_test()
        .unwrap();
    assert!(held.attribute("brand").is_none());
    assert!(held.attribute("color").is_some());
}

/// The server's 32 MiB temporary budget is four retained-table budgets.
/// Scale that same guard down so the test needs only a handful of values.
#[tokio::test]
async fn temporary_byte_cap_omits_an_attribute_before_copying_all_values() {
    assert_eq!(Caps::SERVER.bytes * 4, 32 * 1024 * 1024);
    let mut fx = Fixture::new();
    fx.commit(
        &(0..20)
            .map(|i| {
                record(
                    &format!("b{i}"),
                    &format!("{i:02}-{}", "x".repeat(256)),
                    json!("red"),
                    1.0,
                )
            })
            .collect::<Vec<_>>(),
    );
    let observer = crate::MemoryObserver::new();
    observer.set_pressure_override(Some(crate::PressureLevel::Normal));
    let (table, values) = super::prepared::facet_table::build_with_peak_probe_for_test(
        &fx.index.reader().searcher(),
        &["brand", "color"],
        Caps {
            bytes: 1024,
            ..Caps::SERVER
        },
        &observer,
    );
    assert!(table.attribute("brand").is_none());
    assert_eq!(table.attribute("color").unwrap().top[0].count, 20);
    assert!(values <= 5, "byte cap examined {values} values");
}
