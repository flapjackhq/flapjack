//! Each typo walk runs once per segment: the full search path (counted search,
//! BM25 window score, split-word re-run) and repeated queries reuse it.
use super::typo_terms::walks_on;
use crate::index::settings::IndexSettings;
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::collections::HashMap;

fn segment_ids(manager: &IndexManager) -> Vec<tantivy::index::SegmentId> {
    let index = manager.get_or_load("walks").unwrap();
    index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .map(|reader| reader.segment_id())
        .collect()
}

/// Walks of one term on one segment that ran more than once.
fn duplicates(walks: &[(tantivy::index::SegmentId, Vec<u8>)]) -> Vec<String> {
    let mut seen: HashMap<&(tantivy::index::SegmentId, Vec<u8>), usize> = HashMap::new();
    for walk in walks {
        *seen.entry(walk).or_default() += 1;
    }
    seen.into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|((segment, walk), count)| {
            format!(
                "{count}x {} on {}",
                String::from_utf8_lossy(walk),
                segment.short_uuid_string()
            )
        })
        .collect()
}

#[tokio::test]
async fn typo_walks_run_once_per_segment_across_passes_and_queries() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("walks").unwrap();
    IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "body".into()]),
        ..Default::default()
    }
    .save(temp.path().join("walks/settings.json"))
    .unwrap();
    manager.invalidate_settings_cache("walks");
    // Three commits give three segments.
    for batch in 0..3 {
        let docs = (0..40)
            .map(|i| {
                Document::from_json(&json!({
                    "objectID": format!("{batch}-{i}"),
                    "title": format!("lighthouse harbor {i}"),
                    "body": if i % 7 == 0 { "sea wave keeper" } else { "quiet morning tide" },
                }))
                .unwrap()
            })
            .collect();
        manager.add_documents_sync("walks", docs).await.unwrap();
    }
    let segments = segment_ids(&manager);
    assert!(segments.len() >= 2, "{} segments", segments.len());

    for (shape, query) in [
        ("one word with a typo", "lighthose"),
        ("two words with typos", "lighthose harbr"),
        ("prefix of the last word", "keepr lighth"),
        // Fewer hits than the page: the split-word alternatives re-run it.
        ("under-page re-run", "seawave kepper"),
    ] {
        let before = walks_on(&segments).len();
        let first = manager.search("walks", query, None, None, 20).unwrap();
        let walked = walks_on(&segments);
        assert!(
            walked.len() > before,
            "{shape}: {query:?} walked no term dictionary"
        );
        assert_eq!(
            duplicates(&walked),
            Vec::<String>::new(),
            "{shape}: {query:?} walked the same dictionary more than once"
        );
        let again = manager.search("walks", query, None, None, 20).unwrap();
        assert_eq!(
            walks_on(&segments).len(),
            walked.len(),
            "{shape}: repeating {query:?} walked again"
        );
        assert_eq!(first.total, again.total, "{shape}: {query:?}");
        if shape == "under-page re-run" {
            assert!(first.total < 20, "{shape}: {} hits", first.total);
        }
    }
}
