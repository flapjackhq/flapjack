//! Readers of a decoded stored record that address `objectID` by name
//! (optional filters, custom ranking, distinct) must see the record's id, on
//! both rankers: the fast columns and the stored-record ranker.

use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::query::executor::capture_query_phase_reports;
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::sync::Arc;

use super::complex_text::MAX_TERMS;

/// Every record's text: "shoe" plus enough other words that querying all of
/// them exceeds `MAX_TERMS`.
fn record_text() -> String {
    std::iter::once("shoe".to_string())
        .chain((1..=MAX_TERMS).map(|i| format!("w{i}")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The query each ranker gets: one word ranks on the fast columns; more than
/// `MAX_TERMS` words make the fast ranker decline, so the stored-record ranker
/// orders the hits.
#[derive(Clone, Copy, Debug)]
enum Ranker {
    Fast,
    Stored,
}

impl Ranker {
    fn query(self) -> String {
        match self {
            Ranker::Fast => "shoe".to_string(),
            Ranker::Stored => record_text(),
        }
    }
}

/// An index whose records all hold `record_text()`, written in `ids` order.
async fn index_with(
    settings: IndexSettings,
    ids: &[&str],
) -> (tempfile::TempDir, Arc<IndexManager>) {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("ids").unwrap();
    settings
        .save(temp.path().join("ids/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("ids");
    let docs = ids
        .iter()
        .map(|id| Document::from_json(&json!({"objectID": id, "name": record_text()})).unwrap())
        .collect();
    manager.add_documents_sync("ids", docs).await.unwrap();
    (temp, manager)
}

/// Hit ids, and how many stored records the search decoded.
fn search_ids(
    manager: &IndexManager,
    ranker: Ranker,
    options: &SearchOptions,
) -> (Vec<String>, usize) {
    let index = manager.get_or_load("ids").unwrap();
    let before = index.converter().decoded_document_count();
    let result = manager
        .search_with_options("ids", &ranker.query(), options)
        .unwrap();
    let decoded = index.converter().decoded_document_count() - before;
    let ids = result
        .documents
        .iter()
        .map(|d| d.document.id.clone())
        .collect();
    (ids, decoded)
}

#[tokio::test]
async fn object_id_optional_filter_boosts_the_same_on_both_rankers() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["name".into()]),
        ..Default::default()
    };
    // Equal text: without a boost the tie ranks the larger id first.
    let (_temp, manager) = index_with(settings, &["b", "c"]).await;
    let plain = SearchOptions {
        limit: 10,
        ..Default::default()
    };
    for ranker in [Ranker::Fast, Ranker::Stored] {
        assert_eq!(
            search_ids(&manager, ranker, &plain).0,
            ["c", "b"],
            "{ranker:?}"
        );
    }

    let boost_b = vec![vec![("objectID".to_string(), "b".to_string(), 1.0f32)]];
    let boosted = SearchOptions {
        optional_filter_specs: Some(&boost_b),
        ..plain
    };
    // Warm the fast columns so the counts below measure ranking only.
    search_ids(&manager, Ranker::Fast, &boosted);
    let ((fast_ids, fast_decoded), fast_reports) =
        capture_query_phase_reports(|| search_ids(&manager, Ranker::Fast, &boosted));
    let ((stored_ids, stored_decoded), stored_reports) =
        capture_query_phase_reports(|| search_ids(&manager, Ranker::Stored, &boosted));
    // Decodes also counted the old redundant second execution. Assert the
    // actual ranker instead, independently of how many executions fetch hits.
    assert_eq!(
        fast_reports
            .iter()
            .map(|report| report.ranking_route)
            .collect::<Vec<_>>(),
        ["fast"],
        "fast control decoded {fast_decoded}"
    );
    assert_eq!(
        stored_reports
            .iter()
            .map(|report| report.ranking_route)
            .collect::<Vec<_>>(),
        ["collector:too_many_words"],
        "stored control decoded {stored_decoded}"
    );
    assert_eq!(fast_ids, ["b", "c"], "fast ranker boosts objectID:b");
    assert_eq!(
        stored_ids,
        ["b", "c"],
        "stored-record ranker must boost objectID:b too"
    );
}

#[tokio::test]
async fn custom_ranking_by_object_id_orders_numeric_ids_on_both_rankers() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["name".into()]),
        custom_ranking: Some(vec!["desc(objectID)".into()]),
        ..Default::default()
    };
    let (_temp, manager) = index_with(settings, &["2", "10", "3"]).await;
    let options = SearchOptions {
        limit: 10,
        ..Default::default()
    };
    for ranker in [Ranker::Fast, Ranker::Stored] {
        assert_eq!(
            search_ids(&manager, ranker, &options).0,
            ["10", "3", "2"],
            "desc(objectID) ranks numeric ids as numbers ({ranker:?})"
        );
    }
}

#[tokio::test]
async fn distinct_on_object_id_keeps_every_record() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["name".into()]),
        attribute_for_distinct: Some("objectID".into()),
        ..Default::default()
    };
    let (_temp, manager) = index_with(settings, &["a", "b"]).await;
    let options = SearchOptions {
        limit: 10,
        distinct: Some(1),
        ..Default::default()
    };
    assert_eq!(
        search_ids(&manager, Ranker::Fast, &options).0,
        ["b", "a"],
        "each record is its own distinct group"
    );
}
