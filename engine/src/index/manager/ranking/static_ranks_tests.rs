//! Static rank arrays are built per segment from fast columns when a segment
//! is first seen, never on a query thread and never under a lock a search or
//! write takes.
use super::prepared::{
    fail_static_rank_builds_for_test, hold_static_rank_builds_for_test,
    hold_static_rank_builds_over_for_test,
};
use super::route::CollectorReason;
use super::{FastRankingComputer, GlobalRankingPlan, RankingSortValue};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::Document;
use crate::IndexManager;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(super) const WAIT: Duration = Duration::from_secs(20);

pub(super) fn ranked_settings(custom: &[&str]) -> IndexSettings {
    IndexSettings {
        custom_ranking: Some(custom.iter().map(|s| s.to_string()).collect()),
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    }
}

fn create(base: &Path, tenant: &str, settings: &IndexSettings) -> Arc<IndexManager> {
    let manager = IndexManager::new(base);
    manager.create_tenant(tenant).unwrap();
    save_settings(&manager, base, tenant, settings);
    manager
}

fn save_settings(manager: &IndexManager, base: &Path, tenant: &str, settings: &IndexSettings) {
    settings
        .save(base.join(tenant).join("settings.json"))
        .unwrap();
    manager.invalidate_settings_cache(tenant);
}

pub(super) fn docs(bodies: &[Value]) -> Vec<Document> {
    bodies
        .iter()
        .map(|body| Document::from_json(body).unwrap())
        .collect()
}

fn search_ids(
    manager: &IndexManager,
    tenant: &str,
    query: &str,
    limit: usize,
    offset: usize,
) -> Vec<String> {
    let opts = SearchOptions {
        limit,
        offset,
        ..Default::default()
    };
    manager
        .search_with_options(tenant, query, &opts)
        .unwrap()
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect()
}

/// Why a request ranked under `settings` would not take the fast key on the
/// current reader (`None`: it would), without building or waiting.
pub(super) fn missing_reason(
    manager: &IndexManager,
    tenant: &str,
    settings: &IndexSettings,
) -> Option<CollectorReason> {
    let index = manager.get_or_load(tenant).unwrap();
    let paths = vec!["title".to_string()];
    let plan = Arc::new(
        GlobalRankingPlan::basic("", &paths, Some(settings))
            .with_column_cache(Arc::clone(&index.ranking_columns)),
    );
    FastRankingComputer::prepare(
        plan,
        &index.reader().searcher(),
        &index.converter(),
        &index.inner().schema(),
        None,
    )
    .unwrap()
    .err()
}

fn fast_key_ready(manager: &IndexManager, tenant: &str, settings: &IndexSettings) -> bool {
    missing_reason(manager, tenant, settings).is_none()
}

pub(super) fn wait_for_fast_key(
    manager: &IndexManager,
    tenant: &str,
    settings: &IndexSettings,
) -> bool {
    let deadline = std::time::Instant::now() + WAIT;
    while std::time::Instant::now() < deadline {
        if fast_key_ready(manager, tenant, settings) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// The ranking value of `path` by the rule the engine documents: arrays are
/// flattened along the path; exactly one scalar is that scalar's value,
/// otherwise (none, or several) the record is missing the attribute.
fn brute_value(body: &Value, path: &str) -> RankingSortValue {
    fn leaves<'a>(value: &'a Value, rest: &[&str], out: &mut Vec<&'a Value>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| leaves(item, rest, out)),
            Value::Object(map) => {
                if let Some((head, tail)) = rest.split_first() {
                    if let Some(next) = map.get(*head) {
                        leaves(next, tail, out);
                    }
                }
            }
            Value::Null => {}
            leaf if rest.is_empty() => out.push(leaf),
            _ => {}
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut found = Vec::new();
    if let Some(root) = body.get(parts[0]) {
        leaves(root, &parts[1..], &mut found);
    }
    match found.as_slice() {
        [Value::Bool(b)] => RankingSortValue::Integer(i64::from(*b)),
        // A number past i64 is stored as a float (`Document::from_json`).
        [Value::Number(n)] => match n.as_i64() {
            Some(i) => RankingSortValue::Integer(i),
            None => RankingSortValue::Float(n.as_f64().unwrap()),
        },
        [Value::String(s)] => match s.parse::<i64>() {
            Ok(i) => RankingSortValue::Integer(i),
            Err(_) => RankingSortValue::Text(s.clone()),
        },
        _ => RankingSortValue::Missing,
    }
}

/// Every record ordered by `specs` (missing last in either direction), then
/// by objectID descending, the engine's final tie-break.
pub(super) fn brute_force(bodies: &[Value], specs: &[(&str, bool)]) -> Vec<String> {
    let mut sorted: Vec<&Value> = bodies.iter().collect();
    sorted.sort_by(|a, b| {
        for (path, ascending) in specs {
            let (x, y) = (brute_value(a, path), brute_value(b, path));
            let order = match (&x, &y) {
                (RankingSortValue::Missing, RankingSortValue::Missing) => Ordering::Equal,
                (RankingSortValue::Missing, _) => Ordering::Greater,
                (_, RankingSortValue::Missing) => Ordering::Less,
                _ if *ascending => x.cmp(&y),
                _ => y.cmp(&x),
            };
            if order.is_ne() {
                return order;
            }
        }
        b["objectID"].as_str().cmp(&a["objectID"].as_str())
    });
    sorted
        .into_iter()
        .map(|body| body["objectID"].as_str().unwrap().to_string())
        .collect()
}

fn assert_pages(manager: &IndexManager, tenant: &str, bodies: &[Value], specs: &[(&str, bool)]) {
    let expected = brute_force(bodies, specs);
    for query in ["", "anchor"] {
        let mut actual = Vec::new();
        for offset in (0..bodies.len()).step_by(4) {
            actual.extend(search_ids(manager, tenant, query, 4, offset));
        }
        assert_eq!(actual, expected, "query={query:?} specs={specs:?}");
    }
}

#[tokio::test]
async fn first_query_after_reload_builds_nothing() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = create(temp.path(), "ranked", &ranked_settings(&["desc(pop)"]));
    let bodies: Vec<_> = (0..300)
        .map(|i| json!({"objectID": format!("r{i:03}"), "title": "anchor", "pop": (i * 7) % 300}))
        .collect();
    manager
        .add_documents_sync("ranked", docs(&bodies))
        .await
        .unwrap();
    let index = manager.get_or_load("ranked").unwrap();
    let builds = index.ranking_columns.built_segment_count();
    let decoded = index.converter().decoded_document_count();
    let result = search_ids(&manager, "ranked", "anchor", 10, 0);
    assert_eq!(result, brute_force(&bodies, &[("pop", false)])[..10]);
    assert_eq!(
        index.ranking_columns.built_segment_count() - builds,
        0,
        "the first query after a commit built rank arrays"
    );
    let decoded = index.converter().decoded_document_count() - decoded;
    assert!(
        decoded <= 50,
        "the first query decoded {decoded} stored records of 300; only the retained window may be read"
    );
}

#[tokio::test]
async fn commit_builds_only_new_segments() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = create(temp.path(), "ranked", &ranked_settings(&["asc(pop)"]));
    let mut bodies = Vec::new();
    for batch in 0..4 {
        let added: Vec<_> = (0..20)
            .map(|i| json!({"objectID": format!("b{batch}r{i:02}"), "title": "anchor", "pop": i}))
            .collect();
        bodies.extend(added.clone());
        let index = manager.get_or_load("ranked").unwrap();
        let before = index.ranking_columns.built_segment_count();
        manager
            .add_documents_sync("ranked", docs(&added))
            .await
            .unwrap();
        assert_eq!(
            index.reader().searcher().segment_readers().len(),
            batch + 1,
            "the fixture must not merge"
        );
        assert_eq!(
            index.ranking_columns.built_segment_count() - before,
            1,
            "commit {batch} built arrays for other than exactly its one new segment"
        );
        let before = index.ranking_columns.built_segment_count();
        assert_eq!(
            search_ids(&manager, "ranked", "anchor", 5, 0),
            brute_force(&bodies, &[("pop", true)])[..5]
        );
        assert_eq!(index.ranking_columns.built_segment_count(), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_is_not_blocked_by_a_rank_build() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(pop)"]);
    let manager = create(temp.path(), "held", &settings);
    let mut bodies: Vec<_> = (0..30)
        .map(|i| json!({"objectID": format!("r{i:02}"), "title": "anchor", "pop": i}))
        .collect();
    manager
        .add_documents_sync("held", docs(&bodies))
        .await
        .unwrap();

    let search = |manager: Arc<IndexManager>| async move {
        tokio::time::timeout(
            WAIT,
            tokio::task::spawn_blocking(move || search_ids(&manager, "held", "anchor", 5, 0)),
        )
        .await
        .expect("a search waited for a held rank build")
        .unwrap()
    };

    // An ordinary commit: the writer holds in the build after its reload.
    let hold = hold_static_rank_builds_for_test("held");
    let added = json!({"objectID": "new", "title": "anchor", "pop": 1000});
    bodies.push(added.clone());
    let writer = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.add_documents_sync("held", docs(&[added])).await })
    };
    assert!(hold.wait_reached(WAIT), "the commit never started a build");
    let top = brute_force(&bodies, &[("pop", false)])[..5].to_vec();
    assert_eq!(search(Arc::clone(&manager)).await, top);
    drop(hold);
    writer.await.unwrap().unwrap();

    // A facet rebuild builds after it releases the settings snapshot lock.
    let hold = hold_static_rank_builds_for_test("held");
    let faceted = IndexSettings {
        attributes_for_faceting: vec!["pop".into()],
        ..settings.clone()
    };
    let task = manager.rebuild_facets("held", faceted).unwrap();
    assert!(
        hold.wait_reached(WAIT),
        "the facet rebuild never started a build"
    );
    assert_eq!(search(Arc::clone(&manager)).await, top);
    drop(hold);
    manager.wait_for_facet_rebuild(&task.id).await.unwrap();

    // A cold open builds on its own thread after the load lock.
    let quiesce = manager.quiesce_tenant(&"held".to_owned()).await.unwrap();
    drop(quiesce);
    drop(manager);
    let hold = hold_static_rank_builds_for_test("held");
    let reopened = IndexManager::new(temp.path());
    assert_eq!(search(Arc::clone(&reopened)).await, top);
    assert!(
        hold.wait_reached(WAIT),
        "the cold open never started a build"
    );
    drop(hold);
    assert!(wait_for_fast_key(&reopened, "held", &settings));
}

/// Writes `bodies` in one commit per batch and closes the manager, so the
/// next manager on `base` loads the index cold.
pub(super) async fn stored_index(
    base: &Path,
    tenant: &str,
    settings: &IndexSettings,
    batches: &[Vec<Value>],
) {
    let manager = create(base, tenant, settings);
    for batch in batches {
        manager
            .add_documents_sync(tenant, docs(batch))
            .await
            .unwrap();
    }
    let index = manager.get_or_load(tenant).unwrap();
    assert_eq!(
        index.reader().searcher().segment_readers().len(),
        batches.len(),
        "the fixture must not merge"
    );
    drop(index);
    drop(manager.quiesce_tenant(&tenant.to_owned()).await.unwrap());
}

/// A settings change adding an attribute while the cold open's build (with
/// the old attributes) holds a segment: the change's build must still give
/// the new attribute arrays on every segment, with no later commit, and no
/// array is built twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_builds_give_a_new_attribute_arrays_on_every_segment() {
    let temp = tempfile::TempDir::new().unwrap();
    let batches: Vec<Vec<Value>> = (0..2)
        .map(|batch| {
            (0..10)
                .map(|i| json!({"objectID": format!("b{batch}r{i}"), "title": "anchor", "pop": i, "y": 10 - i}))
                .collect()
        })
        .collect();
    stored_index(
        temp.path(),
        "overlap",
        &ranked_settings(&["desc(pop)"]),
        &batches,
    )
    .await;

    let hold = hold_static_rank_builds_for_test("overlap");
    let reopened = IndexManager::new(temp.path());
    let index = reopened.get_or_load("overlap").unwrap();
    assert!(
        hold.wait_reached(WAIT),
        "the cold open never started a build"
    );
    let wider = ranked_settings(&["desc(pop)", "asc(y)"]);
    save_settings(&reopened, temp.path(), "overlap", &wider);
    // The settings change queues its build on the cold open's thread.
    assert!(index.ranking_columns.background_rerun_queued());
    assert_eq!(index.ranking_columns.background_thread_count(), 1);
    drop(hold);
    assert!(
        wait_for_fast_key(&reopened, "overlap", &wider),
        "a segment claimed by the cold open's build never got the new attribute's arrays"
    );
    // The first pass builds objectID and pop, the queued rerun only y.
    assert_eq!(
        index.ranking_columns.built_array_count(),
        6,
        "two segments, three arrays each, none built twice"
    );
}

/// A commit or a compaction that meets a large segment without arrays (a
/// merge's output, or segments a cold open's build still holds) finishes its
/// task without waiting for that build: the writer builds only segments no
/// larger than what it wrote and leaves the rest to a background build.
/// Requests meanwhile take the exact ranker and stay correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_never_wait_for_a_large_segment_build() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(pop)"]);
    let batches: Vec<Vec<Value>> = (0..2)
        .map(|batch| {
            (0..30)
                .map(|i| json!({"objectID": format!("b{batch}r{i:02}"), "title": "anchor", "pop": i * 2 + batch}))
                .collect()
        })
        .collect();
    stored_index(temp.path(), "gated", &settings, &batches).await;
    let mut bodies = batches.concat();

    // Every build of a segment over 10 records waits here: the cold open's
    // build holds the first stored segment.
    let hold = hold_static_rank_builds_over_for_test("gated", 10);
    let reopened = IndexManager::new(temp.path());
    let index = reopened.get_or_load("gated").unwrap();
    assert!(
        hold.wait_reached(WAIT),
        "the cold open never started a build"
    );
    let added = json!({"objectID": "new", "title": "anchor", "pop": 1000});
    bodies.push(added.clone());
    tokio::time::timeout(WAIT, reopened.add_documents_sync("gated", docs(&[added])))
        .await
        .expect("the commit waited for a large segment's build")
        .unwrap();
    assert!(!fast_key_ready(&reopened, "gated", &settings));
    assert_pages(&reopened, "gated", &bodies, &[("pop", false)]);

    // The merged segment of a compaction is built off the writer thread too.
    tokio::time::timeout(WAIT, reopened.compact_index_sync("gated"))
        .await
        .expect("the compaction waited for the merged segment's build")
        .unwrap();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    assert_pages(&reopened, "gated", &bodies, &[("pop", false)]);

    drop(hold);
    assert!(wait_for_fast_key(&reopened, "gated", &settings));
    assert_pages(&reopened, "gated", &bodies, &[("pop", false)]);
}

/// Every way a stored index is loaded starts its rank build: `get_or_load`,
/// `create_tenant` on a stored index (a first request that saves a rule, a
/// synonym or a replica), and a load that adopts a live write queue's index.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_load_path_starts_the_rank_build() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(pop)"]);
    let bodies: Vec<_> = (0..20)
        .map(|i| json!({"objectID": format!("r{i:02}"), "title": "anchor", "pop": i, "y": 20 - i}))
        .collect();
    stored_index(temp.path(), "loaded", &settings, &[bodies]).await;
    for entry in ["get_or_load", "create_tenant"] {
        let reopened = IndexManager::new(temp.path());
        match entry {
            "get_or_load" => drop(reopened.get_or_load("loaded").unwrap()),
            _ => reopened.create_tenant("loaded").unwrap(),
        }
        assert_eq!(
            reopened.loaded_count(),
            1,
            "{entry} did not cache the index"
        );
        assert!(
            wait_for_fast_key(&reopened, "loaded", &settings),
            "an index loaded through {entry} never built its rank arrays"
        );
        drop(reopened.quiesce_tenant(&"loaded".to_owned()).await.unwrap());
    }
    // A live write queue's index, adopted when the cache no longer holds it,
    // after a settings change that found no loaded index to build for.
    let reopened = IndexManager::new(temp.path());
    reopened
        .add_documents_sync(
            "loaded",
            docs(&[json!({"objectID": "late", "title": "anchor", "pop": 99, "y": 0})]),
        )
        .await
        .unwrap();
    reopened.loaded.remove("loaded");
    let wider = ranked_settings(&["desc(pop)", "asc(y)"]);
    save_settings(&reopened, temp.path(), "loaded", &wider);
    let adopted = reopened.get_or_load("loaded").unwrap();
    let queue = reopened.live_write_queue("loaded").unwrap();
    assert!(
        Arc::ptr_eq(&adopted, &queue.index),
        "the load did not adopt the queue's index"
    );
    assert!(
        wait_for_fast_key(&reopened, "loaded", &wider),
        "an adopted write queue index never built the new attribute's arrays"
    );
}

#[tokio::test]
async fn reload_survives_a_failed_rank_build() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = create(temp.path(), "faulty", &ranked_settings(&["asc(pop)"]));
    let bodies: Vec<_> = (0..12)
        .map(|i| json!({"objectID": format!("r{i:02}"), "title": "anchor", "pop": 12 - i}))
        .collect();
    let failures = fail_static_rank_builds_for_test("faulty");
    manager
        .add_documents_sync("faulty", docs(&bodies))
        .await
        .expect("a failed rank build must not fail the commit");
    assert!(failures.count() > 0, "the fault was never injected");
    assert_eq!(
        missing_reason(&manager, "faulty", &ranked_settings(&["asc(pop)"])),
        Some(CollectorReason::RanksFailed)
    );
    assert_pages(&manager, "faulty", &bodies, &[("pop", true)]);
}

/// Values of every shape the ranking rule names, spread over three segments.
fn mixed_corpus() -> Vec<Vec<Value>> {
    let values = [
        json!(5),
        json!(-2),
        json!(2.5),
        json!(5.0),
        json!(-0.5),
        json!("12"),
        json!("-3"),
        json!("zeta"),
        json!("alpha"),
        json!(true),
        json!(false),
        json!(null),
        json!([7]),
        json!(["beta"]),
        json!([[1]]),
    ];
    let mut segments = vec![Vec::new(), Vec::new(), Vec::new()];
    for (i, value) in values.iter().enumerate() {
        for copy in 0..3 {
            let mut body = json!({
                "objectID": format!("v{i:02}c{copy}"),
                "title": "anchor",
                "b": (i * 5 + copy * 3) % 4,
                "c": format!("t{}", (i + copy) % 5),
            });
            if copy != 2 || i % 4 != 0 {
                body["a"] = value.clone();
            }
            segments[(i + copy) % 3].push(body);
        }
    }
    segments
}

#[tokio::test]
async fn static_ranks_match_brute_force_through_segment_changes() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut settings = ranked_settings(&["asc(a)", "desc(b)"]);
    let manager = create(temp.path(), "mixed", &settings);
    let mut alive = Vec::new();
    for segment in mixed_corpus() {
        alive.extend(segment.clone());
        manager
            .add_documents_sync("mixed", docs(&segment))
            .await
            .unwrap();
    }
    let index = manager.get_or_load("mixed").unwrap();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    assert!(fast_key_ready(&manager, "mixed", &settings));
    assert_pages(&manager, "mixed", &alive, &[("a", true), ("b", false)]);

    // A delete-only commit adds no segment and keeps the fast key.
    let deleted: Vec<String> = alive
        .iter()
        .step_by(5)
        .map(|body| body["objectID"].as_str().unwrap().to_string())
        .collect();
    manager
        .delete_documents_sync("mixed", deleted.clone())
        .await
        .unwrap();
    alive.retain(|body| !deleted.contains(&body["objectID"].as_str().unwrap().to_string()));
    assert!(fast_key_ready(&manager, "mixed", &settings));
    assert_pages(&manager, "mixed", &alive, &[("a", true), ("b", false)]);

    // A merge replaces every segment: correct at once (the exact ranker
    // while the merged segment's background build runs), then fast.
    manager.compact_index_sync("mixed").await.unwrap();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    assert_pages(&manager, "mixed", &alive, &[("a", true), ("b", false)]);
    assert!(wait_for_fast_key(&manager, "mixed", &settings));
    assert_pages(&manager, "mixed", &alive, &[("a", true), ("b", false)]);

    // A customRanking change: correct at once, fast once the new arrays exist.
    for custom in [["desc(a)", "asc(b)"], ["asc(c)", "desc(a)"]] {
        settings = ranked_settings(&custom);
        save_settings(&manager, temp.path(), "mixed", &settings);
        let specs: Vec<(&str, bool)> = custom
            .iter()
            .map(|spec| {
                (
                    &spec[spec.find('(').unwrap() + 1..spec.len() - 1],
                    spec.starts_with("asc"),
                )
            })
            .collect();
        assert_pages(&manager, "mixed", &alive, &specs);
        assert!(wait_for_fast_key(&manager, "mixed", &settings));
        assert_pages(&manager, "mixed", &alive, &specs);
    }
}

#[tokio::test]
async fn several_values_take_the_existing_path_and_rank_as_missing() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["asc(a)"]);
    let manager = create(temp.path(), "multi", &settings);
    let bodies = vec![
        json!({"objectID": "A", "title": "anchor", "a": 3}),
        json!({"objectID": "B", "title": "anchor", "a": [1, 2]}),
        json!({"objectID": "C", "title": "anchor", "a": [0, "x"]}),
        json!({"objectID": "D", "title": "anchor", "a": [4, null]}),
        json!({"objectID": "E", "title": "anchor"}),
    ];
    manager
        .add_documents_sync("multi", docs(&bodies))
        .await
        .unwrap();
    assert_eq!(
        missing_reason(&manager, "multi", &settings),
        Some(CollectorReason::RanksUnsupported)
    );
    assert_pages(&manager, "multi", &bodies, &[("a", true)]);
}

/// A float column cannot hold every integer exactly: past 2^53 an integer
/// sharing it with floats would round. A number past i64::MAX is stored as a
/// float, so u64::MAX ranks as 1.8e19, above every integer here.
#[tokio::test]
async fn integers_beyond_float_precision_take_the_existing_path() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(a)"]);
    let manager = create(temp.path(), "wide", &settings);
    let bodies = vec![
        json!({"objectID": "A", "title": "anchor", "a": 9_007_199_254_740_993_u64}),
        json!({"objectID": "B", "title": "anchor", "a": 9_007_199_254_740_992.0}),
        json!({"objectID": "C", "title": "anchor", "a": u64::MAX}),
        json!({"objectID": "D", "title": "anchor", "a": -1.5}),
        json!({"objectID": "E", "title": "anchor", "a": 9_007_199_254_740_992_i64}),
    ];
    manager
        .add_documents_sync("wide", docs(&bodies))
        .await
        .unwrap();
    assert!(!fast_key_ready(&manager, "wide", &settings));
    assert_pages(&manager, "wide", &bodies, &[("a", false)]);
}

/// Deliberate difference from the pre-column ranker: a one-element array
/// ranks as its element, because a fast column cannot tell `[7]` from `7`.
#[tokio::test]
async fn one_element_array_ranks_as_its_element() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["asc(price)"]);
    let manager = create(temp.path(), "single", &settings);
    let bodies = vec![
        json!({"objectID": "A", "title": "anchor", "price": 1}),
        json!({"objectID": "B", "title": "anchor", "price": [0]}),
        json!({"objectID": "C", "title": "anchor"}),
    ];
    manager
        .add_documents_sync("single", docs(&bodies))
        .await
        .unwrap();
    assert!(fast_key_ready(&manager, "single", &settings));
    assert_eq!(
        search_ids(&manager, "single", "anchor", 3, 0),
        ["B", "A", "C"]
    );
}

#[tokio::test]
async fn budget_refusal_leaves_the_segment_on_the_exact_ranker() {
    use crate::index::memory_observer::PressureLevel;
    use crate::MemoryObserver;
    let temp = tempfile::TempDir::new().unwrap();
    let manager = create(temp.path(), "tight", &ranked_settings(&["asc(pop)"]));
    let bodies: Vec<_> = (0..10)
        .map(|i| json!({"objectID": format!("r{i}"), "title": "anchor", "pop": i}))
        .collect();
    manager
        .add_documents_sync("tight", docs(&bodies))
        .await
        .unwrap();
    let index = manager.get_or_load("tight").unwrap();
    let fields = vec!["pop".to_string()];
    let searcher = index.reader().searcher();
    let cache = super::RankingColumnsCache::default();
    let refusing = MemoryObserver::new_with_config(80, 90, 1 << 50);
    refusing.set_pressure_override(Some(PressureLevel::Elevated));
    cache.build_unseen(index.reader(), &fields, "tight", &refusing, None);
    assert_eq!(
        cache
            .lookup(&fields, searcher.segment_readers(), None)
            .unwrap()
            .err(),
        Some(CollectorReason::RanksRefused)
    );
    assert_eq!(super::prepared::refusal_logs_for_test("tight"), 1);
    // Every later pass tries a refused segment again: still refused while
    // memory is short, built once it is not. Only the first refusal logs.
    cache.build_unseen(index.reader(), &fields, "tight", &refusing, None);
    assert_eq!(super::prepared::refusal_logs_for_test("tight"), 1);
    assert_eq!(
        cache
            .lookup(&fields, searcher.segment_readers(), None)
            .unwrap()
            .err(),
        Some(CollectorReason::RanksRefused)
    );
    let admitting = MemoryObserver::new_with_config(80, 90, 1 << 50);
    cache.build_unseen(index.reader(), &fields, "tight", &admitting, None);
    assert!(cache
        .lookup(&fields, searcher.segment_readers(), None)
        .unwrap()
        .is_ok());
    // The index's own cache, built under the real budget, ranks on the key.
    assert!(index
        .ranking_columns
        .lookup(&fields, searcher.segment_readers(), None)
        .unwrap()
        .is_ok());
}

/// `drop(...)` or a `let _` binding of any name (`let _ =`, `let _unbuilt =`).
fn discards_its_result(code: &str) -> bool {
    code.contains("drop(")
        || code.split("let _").skip(1).any(|rest| {
            rest.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_')
                .trim_start()
                .starts_with(['=', ':'])
        })
}

#[test]
fn discarded_reload_results_are_recognised() {
    for code in [
        "drop(index.result()?);",
        "let _ = index.result()?;",
        "let _unbuilt = index.result()?;",
        "let _unbuilt: UnbuiltRanks = index.result()?;",
    ] {
        assert!(discards_its_result(code), "{code}");
    }
    for code in ["let unbuilt = index.result()?;", "index.result()?.build();"] {
        assert!(!discards_its_result(code), "{code}");
    }
}

#[test]
fn every_reader_reload_goes_through_the_owner() {
    // Built at run time so this file does not match itself.
    let needles = [
        format!("reader().{}()", "reload"),
        format!("reader.{}()", "reload"),
    ];
    // Raw Tantivy fixtures with no engine index around their reader.
    let raw_tantivy = [
        "src/query/algolia_filters.rs",
        "src/query/executor/parity_fixtures.rs",
        "src/query/filter_edge_tests.rs",
    ];
    // Discarding `Index::reload`'s result builds nothing; `must_use` cannot
    // see through these. Oplog replay runs under the load lock, and its
    // caller publishes the index, which starts the build.
    let reload = format!(".{}()", "reload");
    let dropped_on_purpose = (
        "src/index/manager/recovery.rs",
        format!("drop(context.index{reload}?);"),
    );
    let owner = format!("self.{}", needles[1]);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut pending: Vec<_> = [
        "src",
        "flapjack-http/src",
        "flapjack-replication/src",
        "flapjack-server/src",
    ]
    .iter()
    .map(|dir| root.join(dir))
    .collect();
    let mut offenders = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            if raw_tantivy.contains(&relative.as_str()) {
                continue;
            }
            for (number, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                if code.contains(&reload)
                    && discards_its_result(code)
                    && (relative.as_str(), code)
                        != (dropped_on_purpose.0, dropped_on_purpose.1.as_str())
                {
                    offenders.push(format!("{relative}:{}: {code}", number + 1));
                    continue;
                }
                if !needles.iter().any(|needle| code.contains(needle)) {
                    continue;
                }
                // The owner: `Index::reload` in index/mod.rs.
                if relative == "src/index/mod.rs" && code.starts_with(&owner) {
                    continue;
                }
                offenders.push(format!("{relative}:{}: {code}", number + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "reload readers through `Index::reload`, then build() or spawn(), so new segments get rank arrays:\n{}",
        offenders.join("\n")
    );
}

/// Fixture for the size runs: objectID, a title whose first word is in nine
/// records of ten, a numeric and a unique string attribute, customRanking on
/// both; 18 segments. Built once per directory; runs work on clones of it.
fn size_fixture(dir: &Path, records: usize) {
    use rand::{Rng, SeedableRng};
    if dir.join("bench/settings.json").exists() {
        return;
    }
    let manager = IndexManager::new(dir);
    manager.create_tenant("bench").unwrap();
    let settings = ranked_settings(&["desc(pop)", "asc(sku)"]);
    save_settings(&manager, dir, "bench", &settings);
    let index = manager.get_or_load("bench").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 1_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let mut rng = rand::rngs::StdRng::seed_from_u64(20_261_205);
    const WORDS: [&str; 8] = [
        "delta", "echo", "golf", "hotel", "india", "kilo", "lima", "mike",
    ];
    let per_segment = records.div_ceil(18);
    for i in 0..records {
        let first = if rng.gen_bool(0.9) { "alpha" } else { "bravo" };
        let title = format!(
            "{first} {} {}",
            WORDS[rng.gen_range(0..WORDS.len())],
            WORDS[rng.gen_range(0..WORDS.len())]
        );
        let body = json!({
            "objectID": format!("r{i:07}"),
            "title": title,
            "pop": rng.gen_range(0..1_000_000i64),
            "sku": format!("sku-{:016x}", rng.gen::<u64>()),
        });
        let doc = Document::from_json(&body).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % per_segment == per_segment - 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
}

/// A clone of the fixture for one run (APFS clones share blocks).
fn size_run_dir() -> (std::path::PathBuf, tempfile::TempDir) {
    let fixture = std::path::PathBuf::from(std::env::var("FLAPJACK_STATIC_RANKS_DIR").unwrap());
    let records: usize = std::env::var("FLAPJACK_STATIC_RANKS_RECORDS")
        .unwrap()
        .parse()
        .unwrap();
    let started = std::time::Instant::now();
    size_fixture(&fixture, records);
    eprintln!("fixture ready in {:?}", started.elapsed());
    let run = tempfile::TempDir::new_in(fixture.parent().unwrap()).unwrap();
    let status = std::process::Command::new("cp")
        .args(["-c", "-R"])
        .arg(fixture.join("bench"))
        .arg(run.path())
        .status()
        .unwrap();
    assert!(status.success());
    (run.path().to_path_buf(), run)
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let started = std::time::Instant::now();
    let value = f();
    (value, started.elapsed().as_secs_f64() * 1e3)
}

/// Build time of each array kind over the index's current segments, on a
/// fresh cache so nothing is reused.
fn report_build_cost(index: &crate::index::Index, when: &str) {
    let searcher = index.reader().searcher();
    let segments = searcher.segment_readers().len();
    let records: u32 = searcher.segment_readers().iter().map(|s| s.max_doc()).sum();
    for (label, fields) in [
        ("objectID only", vec![]),
        ("objectID + pop", vec!["pop"]),
        ("objectID + sku", vec!["sku"]),
    ] {
        let fields: Vec<String> = fields.into_iter().map(String::from).collect();
        let cache = super::RankingColumnsCache::default();
        let (_, ms) = timed(|| {
            cache.build_unseen(
                index.reader(),
                &fields,
                "size",
                crate::MemoryObserver::global(),
                None,
            )
        });
        assert!(cache
            .lookup(&fields, searcher.segment_readers(), None)
            .unwrap()
            .is_ok());
        eprintln!(
            "SIZE build {when}, {label}: {ms:.1} ms total over {segments} segments ({:.1} ms each), {} bytes",
            ms / segments as f64,
            records as usize * 4 * (fields.len() + 1)
        );
    }
}

/// Latency around a cold open, an ordinary commit and a large merge, with
/// customRanking set, for a broad one-word query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR, FLAPJACK_STATIC_RANKS_RECORDS and --release"]
async fn static_ranks_latency_at_size() {
    let (dir, _run) = size_run_dir();
    let query = |manager: &IndexManager| timed(|| search_ids(manager, "bench", "alpha", 20, 0)).1;
    let manager = IndexManager::new(&dir);
    let (index, open_ms) = timed(|| manager.get_or_load("bench").unwrap());
    eprintln!(
        "SIZE cold open (load lock held at most this): {open_ms:.1} ms, {} records, {} segments",
        index.reader().searcher().num_docs(),
        index.reader().searcher().segment_readers().len()
    );
    let opened = std::time::Instant::now();
    let mut fast_in_a_row = 0;
    // Until three fast queries in a row, or two minutes.
    while opened.elapsed() < Duration::from_secs(120) {
        let ms = query(&manager);
        eprintln!(
            "SIZE after open +{:.0} ms: query {ms:.1} ms",
            opened.elapsed().as_secs_f64() * 1e3 - ms
        );
        fast_in_a_row = if ms < 100.0 { fast_in_a_row + 1 } else { 0 };
        if fast_in_a_row == 3 {
            break;
        }
    }
    report_build_cost(&index, "after open");
    let added = json!({"objectID": "added", "title": "alpha extra", "pop": 5, "sku": "sku-added"});
    let started = std::time::Instant::now();
    manager
        .add_documents_sync("bench", docs(&[added]))
        .await
        .unwrap();
    let commit_ms = started.elapsed().as_secs_f64() * 1e3;
    eprintln!("SIZE ordinary commit (write to searchable): {commit_ms:.1} ms");
    for n in 1..=3 {
        eprintln!("SIZE query {n} after commit: {:.1} ms", query(&manager));
    }
    // That commit started a background merge of the opened segments; the
    // next commit's reload is the one that shows the merged segment.
    tokio::time::sleep(Duration::from_secs(30)).await;
    let before = index.reader().searcher().segment_readers().len();
    let added = json!({"objectID": "added2", "title": "alpha more", "pop": 6, "sku": "sku-added2"});
    let started = std::time::Instant::now();
    manager
        .add_documents_sync("bench", docs(&[added]))
        .await
        .unwrap();
    eprintln!(
        "SIZE commit showing the background merge ({before} -> {} segments): {:.1} ms",
        index.reader().searcher().segment_readers().len(),
        started.elapsed().as_secs_f64() * 1e3
    );
    for n in 1..=3 {
        eprintln!(
            "SIZE query {n} after that commit: {:.1} ms",
            query(&manager)
        );
    }
    tokio::time::sleep(Duration::from_secs(30)).await;
    let started = std::time::Instant::now();
    let mut compacted = manager.compact_index_sync("bench").await;
    for _ in 0..3 {
        if compacted.is_ok() {
            break;
        }
        // A background merge still owned some segments.
        tokio::time::sleep(Duration::from_secs(10)).await;
        compacted = manager.compact_index_sync("bench").await;
    }
    compacted.unwrap();
    let compact_ms = started.elapsed().as_secs_f64() * 1e3;
    eprintln!(
        "SIZE compaction of {} segments: {compact_ms:.1} ms",
        index.reader().searcher().segment_readers().len()
    );
    for n in 1..=3 {
        eprintln!("SIZE query {n} after compaction: {:.1} ms", query(&manager));
    }
    report_build_cost(&index, "after compaction");
}

/// Today's caps refuse the fast key above about 6.7 million records, or for a
/// unique string attribute near 3 million; arrays have no cap now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR at 3M records and --release"]
async fn large_unique_attribute_stays_on_the_fast_key() {
    let (dir, _run) = size_run_dir();
    let manager = IndexManager::new(&dir);
    let index = manager.get_or_load("bench").unwrap();
    assert!(index.reader().searcher().num_docs() >= 3_000_000);
    let settings = ranked_settings(&["desc(pop)", "asc(sku)"]);
    let (ready, ms) = timed(|| wait_for_fast_key(&manager, "bench", &settings));
    eprintln!("SIZE fast key ready={ready} after {ms:.0} ms");
    assert!(
        ready,
        "the 3M fixture with a unique string attribute left the fast key"
    );
}
