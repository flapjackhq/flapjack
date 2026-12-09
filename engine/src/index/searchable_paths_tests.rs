use super::Reads;
use crate::index::settings::IndexSettings;
use crate::index::{Index, SearchOptions};
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};

/// The set before per-segment reads: every term of every segment streamed,
/// each path taken from before its first `\0s`.
fn full_recompute(index: &Index) -> Vec<String> {
    let field = index.inner().schema().get_field("_json_search").unwrap();
    let searcher = index.reader().searcher();
    let mut paths = BTreeSet::new();
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(field).unwrap();
        let mut terms = inverted.terms().stream().unwrap();
        while terms.advance() {
            let key = terms.key();
            if let Some(pos) = key.windows(2).position(|w| w == b"\0s") {
                paths.insert(String::from_utf8_lossy(&key[..pos]).into_owned());
            }
        }
    }
    paths.into_iter().collect()
}

/// `count` records whose bodies hold distinct words, so each segment has
/// thousands of terms but only a few paths.
fn records(from: usize, count: usize) -> Vec<serde_json::Value> {
    (from..from + count)
        .map(|i| {
            json!({
                "objectID": format!("r{i}"),
                "title": format!("title {i}"),
                "body": format!("alpha{i} beta{i} gamma{i}"),
                "meta": {"tag": format!("tag{}", i % 7)},
            })
        })
        .collect()
}

fn index_with_segments(dir: &std::path::Path, segments: usize) -> Index {
    let index = Index::create_in_dir(dir).unwrap();
    for s in 0..segments {
        index.add_documents_simple(&records(s * 400, 400)).unwrap();
    }
    index
}

fn reads(index: &Index) -> Reads {
    index.searchable_paths.reads()
}

fn segment_count(index: &Index) -> usize {
    index.reader().searcher().segment_readers().len()
}

fn merge_all(index: &Index) {
    let ids = index.inner().searchable_segment_ids().unwrap();
    let mut writer = index.writer().unwrap();
    writer.merge(&ids).wait().unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
}

#[test]
fn a_search_after_a_commit_reads_only_the_new_segment() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with_segments(dir.path(), 3);
    index.searchable_paths();
    let before = reads(&index);
    assert_eq!(before.segments, 3);

    index
        .add_documents_simple(&[json!({"objectID": "new", "title": "one more"})])
        .unwrap();
    assert_eq!(segment_count(&index), 4);
    index.searchable_paths();
    assert_eq!(reads(&index).segments - before.segments, 1);

    let settled = reads(&index);
    index.searchable_paths();
    assert_eq!(reads(&index), settled, "a settled index reads nothing");
}

#[test]
fn a_search_after_a_merge_reads_a_few_terms_per_path_not_the_segment() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with_segments(dir.path(), 2);
    let expected = index.searchable_paths();
    merge_all(&index);
    assert_eq!(segment_count(&index), 1);
    let field = index.inner().schema().get_field("_json_search").unwrap();
    let searcher = index.reader().searcher();
    let merged_terms = searcher.segment_readers()[0]
        .inverted_index(field)
        .unwrap()
        .terms()
        .num_terms();
    assert!(merged_terms > 2_000, "{merged_terms}");

    let before = reads(&index);
    assert_eq!(index.searchable_paths(), expected);
    let after = reads(&index);
    assert_eq!(after.segments - before.segments, 1);
    // One read per path plus the final empty seek; a stream reads them all.
    assert!(
        after.terms - before.terms <= expected.len() + 1,
        "read {} of {merged_terms} terms for {} paths",
        after.terms - before.terms,
        expected.len()
    );
}

#[test]
fn twenty_concurrent_first_searches_read_the_new_segment_once() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(index_with_segments(dir.path(), 3));
    index.searchable_paths();
    index
        .add_documents_simple(&[json!({"objectID": "new", "fresh": "word"})])
        .unwrap();
    let before = reads(&index);
    let barrier = Arc::new(Barrier::new(20));
    let results: Vec<Vec<String>> = (0..20)
        .map(|_| {
            let (index, barrier) = (Arc::clone(&index), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                index.searchable_paths()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(reads(&index).segments - before.segments, 1);
    let expected = full_recompute(&index);
    assert!(expected.contains(&"fresh".to_string()));
    assert!(results.iter().all(|paths| *paths == expected));
}

#[test]
fn the_kept_union_equals_a_full_recompute_across_commit_delete_and_merge() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with_segments(dir.path(), 2);
    assert_eq!(index.searchable_paths(), full_recompute(&index));

    index
        .add_documents_simple(&[json!({"objectID": "n", "nested": {"deep": {"leaf": "x"}}})])
        .unwrap();
    assert_eq!(index.searchable_paths(), full_recompute(&index));
    assert!(index
        .searchable_paths()
        .contains(&"nested\u{1}deep\u{1}leaf".to_string()));

    let id_field = index.inner().schema().get_field("_id").unwrap();
    let mut writer = index.writer().unwrap();
    writer.delete_term(tantivy::Term::from_field_text(id_field, "n"));
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.searchable_paths(), full_recompute(&index));

    merge_all(&index);
    assert_eq!(segment_count(&index), 1);
    // The merge drops the deleted record's terms; both sides agree.
    assert_eq!(index.searchable_paths(), full_recompute(&index));
    assert!(!index
        .searchable_paths()
        .contains(&"nested\u{1}deep\u{1}leaf".to_string()));
}

fn search_total(manager: &IndexManager, tenant: &str, query: &str) -> usize {
    manager
        .search_with_options(tenant, query, &SearchOptions::default())
        .unwrap()
        .total
}

#[tokio::test]
async fn a_new_attribute_and_a_searchable_attributes_change_take_effect_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(dir.path());
    manager.create_tenant("t").unwrap();
    let docs = |bodies: Vec<serde_json::Value>| -> Vec<Document> {
        bodies
            .iter()
            .map(|b| Document::from_json(b).unwrap())
            .collect()
    };
    manager
        .add_documents_sync("t", docs(records(0, 400)))
        .await
        .unwrap();
    // Warms the paths before the commit below.
    assert!(search_total(&manager, "t", "alpha3") > 0);

    // The first search after the commit finds a record by a path no
    // earlier segment held.
    manager
        .add_documents_sync(
            "t",
            docs(vec![json!({"objectID": "z", "brand_new": "zebracorn"})]),
        )
        .await
        .unwrap();
    assert_eq!(search_total(&manager, "t", "zebracorn"), 1);

    // searchableAttributes narrows and widens the paths on the next search.
    let save = |attributes: &[&str]| {
        IndexSettings {
            searchable_attributes: Some(attributes.iter().map(|a| a.to_string()).collect()),
            ..Default::default()
        }
        .save(dir.path().join("t").join("settings.json"))
        .unwrap();
        manager.invalidate_settings_cache("t");
    };
    save(&["title"]);
    assert_eq!(search_total(&manager, "t", "zebracorn"), 0);
    save(&["title", "brand_new"]);
    assert_eq!(search_total(&manager, "t", "zebracorn"), 1);

    let index = manager.get_or_load("t").unwrap();
    assert_eq!(index.searchable_paths(), full_recompute(&index));
}

/// The load/create paths must prepare text dictionaries before publishing the
/// index. Inspect the existing read counter rather than time a small dictionary.
async fn stored_path_fixture() -> (tempfile::TempDir, Arc<IndexManager>) {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("warm").unwrap();
    let settings = IndexSettings {
        attributes_for_faceting: vec!["category".into(), "brand".into()],
        ..Default::default()
    };
    settings
        .save(root.path().join("warm/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("warm");
    manager
        .add_documents_sync(
            "warm",
            (0..50)
                .map(|i| {
                    Document::from_json(&json!({"objectID":format!("doc{i}"),
            "name":format!("product {i}"),"category":format!("cat{}",i%10),
            "brand":format!("brand{}",i%5)}))
                    .unwrap()
                })
                .collect(),
        )
        .await
        .unwrap();
    manager.unload(&"warm".into()).unwrap();
    (root, manager)
}

fn assert_paths_prepared(index: &Index) {
    let prepared = reads(index);
    assert!(
        prepared.segments > 0,
        "index was published before its path dictionaries were read"
    );
    let paths = index.searchable_paths();
    assert_eq!(paths, vec!["brand", "category", "name"]);
    assert_eq!(
        reads(index),
        prepared,
        "first caller had to prepare the dictionaries"
    );
}

#[tokio::test]
async fn test_searchable_paths_warm_on_load() {
    let (_root, manager) = stored_path_fixture().await;
    let loaded = manager.get_or_load("warm").unwrap();
    assert_paths_prepared(&loaded);
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn test_searchable_paths_warm_on_create_existing() {
    let (root, previous) = stored_path_fixture().await;
    previous.graceful_shutdown().await;
    let manager = IndexManager::new(root.path());
    manager.create_tenant("warm").unwrap();
    let loaded = manager.get_or_load("warm").unwrap();
    assert_paths_prepared(&loaded);
    manager.graceful_shutdown().await;
}
