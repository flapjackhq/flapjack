//! Opt-in timing harness for `distinct: 1` at size. Ignored by default; run
//! it with an optimized build:
//!
//! FLAPJACK_DISTINCT_BENCH_DIR=<dir> FLAPJACK_DISTINCT_BENCH_RECORDS=3000000 \
//!   cargo test --release --lib -- --ignored distinct_cost_at_size --nocapture
//!
//! One fixture serves every key row: each record holds one attribute per key
//! shape, and `attributeForDistinct` is a setting that needs no rewrite. It is
//! written in five equal commits in ascending objectID order, measured, then
//! merged to one segment and measured again (the first request after the
//! merge is its own row). Each row also runs with `distinct: false`. The
//! merge leaves the directory unfit for a rerun: give each run a new one.
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::time::Instant;

/// Key shapes: attribute name and how a record's key derives from its number.
const KEYS: [&str; 5] = ["s1m", "i1m", "sall", "iall", "mix"];

fn record(i: usize) -> serde_json::Value {
    let group = i % 1_000_000;
    json!({
        "objectID": format!("r{i:08}"),
        "title": "item",
        "rank": i % 1000,
        "s1m": format!("g{group:07}"),
        "i1m": group,
        "sall": format!("u{i:08}"),
        "iall": i,
        // Half the keys are strings: two import batches of one integer key.
        "mix": if group.is_multiple_of(2) { json!(group.to_string()) } else { json!(group) },
    })
}

fn settings(attribute: &str, custom: bool) -> IndexSettings {
    IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attribute_for_distinct: Some(attribute.into()),
        custom_ranking: custom.then(|| vec!["desc(rank)".into()]),
        ..Default::default()
    }
}

fn build(dir: &std::path::Path, records: usize) -> std::sync::Arc<IndexManager> {
    let manager = IndexManager::new(dir);
    if dir.join("bench/settings.json").exists() {
        // A reused fixture must be the one this run asks for, unmerged, or
        // the five-segment rows would be skipped without a word.
        let index = manager.get_or_load("bench").unwrap();
        let searcher = index.reader().searcher();
        let (docs, segments) = (searcher.num_docs(), searcher.segment_readers().len());
        assert!(
            docs == records as u64 && segments == 5,
            "{} holds {docs} records in {segments} segments, not {records} in 5: \
             give FLAPJACK_DISTINCT_BENCH_DIR a new directory",
            dir.display()
        );
        return manager;
    }
    manager.create_tenant("bench").unwrap();
    let base = settings("s1m", false);
    base.save(dir.join("bench/settings.json")).unwrap();
    manager.invalidate_settings_cache("bench");
    let index = manager.get_or_load("bench").unwrap();
    // One indexing thread: each commit is exactly one segment.
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 2_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let per_segment = records.div_ceil(5);
    for i in 0..records {
        let doc = Document::from_json(&record(i)).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&base)).unwrap())
            .unwrap();
        if i % per_segment == per_segment - 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    manager
}

fn median(sorted: &[f64]) -> f64 {
    sorted[sorted.len() / 2]
}

fn max(sorted: &[f64]) -> f64 {
    sorted[sorted.len() - 1]
}

struct Request {
    name: &'static str,
    query: &'static str,
    custom: bool,
    limit: usize,
    offset: usize,
}

const REQUESTS: [Request; 5] = [
    Request {
        name: "empty, default order",
        query: "",
        custom: false,
        limit: 20,
        offset: 0,
    },
    Request {
        name: "empty, customRanking",
        query: "",
        custom: true,
        limit: 20,
        offset: 0,
    },
    Request {
        name: "a word on every record",
        query: "item",
        custom: false,
        limit: 20,
        offset: 0,
    },
    Request {
        name: "hitsPerPage 0",
        query: "",
        custom: false,
        limit: 0,
        offset: 0,
    },
    Request {
        name: "page 49",
        query: "",
        custom: false,
        limit: 20,
        offset: 980,
    },
];

fn run(manager: &IndexManager, request: &Request, distinct: u32) -> (usize, bool) {
    let result = manager
        .search_with_options(
            "bench",
            request.query,
            &SearchOptions {
                limit: request.limit,
                offset: request.offset,
                distinct: Some(distinct),
                ..Default::default()
            },
        )
        .unwrap();
    (result.total, result.exhaustive_nb_hits)
}

fn use_settings(dir: &std::path::Path, manager: &IndexManager, attribute: &str, custom: bool) {
    settings(attribute, custom)
        .save(dir.join("bench/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("bench");
}

fn measure(dir: &std::path::Path, manager: &std::sync::Arc<IndexManager>, segments: &str) {
    const ALONE: usize = 20;
    const CONCURRENT: usize = 20;
    for (key_index, attribute) in KEYS.into_iter().enumerate() {
        for request in &REQUESTS {
            use_settings(dir, manager, attribute, request.custom);
            // `distinct: false` does not read the key: measured once.
            let modes: &[u32] = if key_index == 0 { &[1, 0] } else { &[1] };
            for &distinct in modes {
                let (total, exhaustive) = run(manager, request, distinct);
                let mut alone: Vec<f64> = (0..ALONE)
                    .map(|_| {
                        let started = Instant::now();
                        run(manager, request, distinct);
                        started.elapsed().as_secs_f64() * 1000.0
                    })
                    .collect();
                alone.sort_by(f64::total_cmp);
                let mut together: Vec<f64> = std::thread::scope(|scope| {
                    let handles: Vec<_> = (0..CONCURRENT)
                        .map(|_| {
                            scope.spawn(|| {
                                (0..2)
                                    .map(|_| {
                                        let started = Instant::now();
                                        run(manager, request, distinct);
                                        started.elapsed().as_secs_f64() * 1000.0
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .flat_map(|handle| handle.join().unwrap())
                        .collect()
                });
                together.sort_by(f64::total_cmp);
                eprintln!(
                    "BENCH segments={segments} key={attribute} request={:?} distinct={distinct} \
                     nbHits={total} exhaustive={exhaustive} p50_ms={:.1} max_ms={:.1} \
                     max_at_{CONCURRENT}_ms={:.1}",
                    request.name,
                    median(&alone),
                    max(&alone),
                    max(&together),
                );
            }
        }
        let held = held_bytes(manager, attribute);
        eprintln!("BENCH segments={segments} key={attribute} count_bytes_held={held}");
    }
}

/// Peak bytes the group count holds for an empty query over every record.
fn held_bytes(manager: &IndexManager, attribute: &str) -> usize {
    use crate::query::executor::distinct::{DistinctGroups, GroupCountCollector, GROUP_BYTES_CAP};
    let index = manager.get_or_load("bench").unwrap();
    let searcher = index.reader().searcher();
    let groups = DistinctGroups::with_cap(attribute, GROUP_BYTES_CAP);
    searcher
        .search(
            &tantivy::query::AllQuery,
            &GroupCountCollector::new(
                std::sync::Arc::clone(&groups),
                searcher.segment_readers().len(),
            ),
        )
        .unwrap();
    groups.peak_bytes()
}

#[tokio::test]
#[ignore = "timing harness; needs FLAPJACK_DISTINCT_BENCH_DIR and an optimized build"]
async fn distinct_cost_at_size() {
    let dir = std::path::PathBuf::from(std::env::var("FLAPJACK_DISTINCT_BENCH_DIR").unwrap());
    let records: usize = std::env::var("FLAPJACK_DISTINCT_BENCH_RECORDS")
        .map(|v| v.parse().unwrap())
        .unwrap_or(600_000);
    let started = Instant::now();
    let manager = build(&dir, records);
    eprintln!("fixture ready in {:?}", started.elapsed());
    let index = manager.get_or_load("bench").unwrap();
    index.reload().unwrap().build();
    let segments = index.reader().searcher().segment_readers().len();
    eprintln!(
        "BENCH machine cores={} segments={segments} docs={}",
        std::thread::available_parallelism().unwrap(),
        index.reader().searcher().num_docs()
    );
    assert_eq!(segments, 5, "one segment per commit");
    measure(&dir, &manager, "5");
    // The reload after the merge builds rank arrays for the saved
    // settings: save the customRanking ones the next rows use, so they
    // time the grouped ranker on a fresh reader, not the exact ranker
    // that serves a segment whose arrays are still building.
    use_settings(&dir, &manager, KEYS[0], true);
    let mut writer: tantivy::IndexWriter = index
        .inner()
        .writer_with_num_threads(1, 500_000_000)
        .unwrap();
    let ids = index.inner().searchable_segment_ids().unwrap();
    writer.merge(&ids).wait().unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    for attribute in KEYS {
        for distinct in [1, 0] {
            use_settings(&dir, &manager, attribute, true);
            let started = Instant::now();
            let (total, _) = run(&manager, &REQUESTS[1], distinct);
            eprintln!(
                "BENCH first request after a merge key={attribute} distinct={distinct} \
                 nbHits={total} ms={:.1}",
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
    measure(&dir, &manager, "1");
}
