//! Size runs for the searchable paths a search reads before ranking:
//! - the first search after a one-record commit, against a settled search,
//!   and twenty first searches at once after one;
//! - searches started 0.2 s after a whole-index merge (N one-word and N
//!   empty-query searches together, N = 1, then 10);
//! - a cold open, and the first search after it.
//!
//! Times run from a search's start to its result, which is when the search
//! handler can send response headers.
//!
//! `FLAPJACK_STATIC_RANKS_DIR` names a folder holding a `bench` index (the
//! static ranks size fixture); every run works on an APFS clone of it.
//! `FLAPJACK_SIZE_RUNS` sets the runs (default 3).

use flapjack::index::SearchOptions;
use flapjack::types::Document;
use flapjack::IndexManager;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

/// Every search right after a merge or a cold open answers within this: the
/// Node client gives up on a host after 2 s without response headers.
const LIMIT_MS: f64 = 2000.0;

fn runs() -> usize {
    std::env::var("FLAPJACK_SIZE_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(3)
}

fn clone_fixture() -> (PathBuf, tempfile::TempDir) {
    let fixture = PathBuf::from(std::env::var("FLAPJACK_STATIC_RANKS_DIR").unwrap());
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

/// As a server runs a request that arrives now: its searches may wait for a
/// running rank build until 1.5 s after arrival.
fn timed_search(manager: &IndexManager, query: &str) -> f64 {
    let started = Instant::now();
    let opts = SearchOptions {
        limit: 20,
        arrived: Some(started),
        ..Default::default()
    };
    manager.search_with_options("bench", query, &opts).unwrap();
    started.elapsed().as_secs_f64() * 1e3
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR and --release"]
async fn first_search_after_a_one_record_commit_at_size() {
    for run in 1..=runs() {
        let (dir, _clone) = clone_fixture();
        let manager = IndexManager::new(&dir);
        manager.get_or_load("bench").unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        timed_search(&manager, "alpha");
        for commit in 1..=5 {
            let mut record = serde_json::json!({
                "objectID": format!("late{run}-{commit}"),
                "title": "alpha late",
            });
            // A path no earlier segment holds.
            record[format!("fresh{commit}")] = "zebracorn".into();
            manager
                .add_documents_sync("bench", vec![Document::from_json(&record).unwrap()])
                .await
                .unwrap();
            let first = timed_search(&manager, "alpha");
            let settled = timed_search(&manager, "alpha");
            eprintln!(
                "COMMIT run {run} commit {commit} first {first:.1} ms settled {settled:.1} ms"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR and --release"]
async fn twenty_first_searches_after_a_one_record_commit_at_size() {
    for run in 1..=runs() {
        let (dir, _clone) = clone_fixture();
        let manager = IndexManager::new(&dir);
        manager.get_or_load("bench").unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        timed_search(&manager, "alpha");
        for commit in 1..=3 {
            let record = serde_json::json!({
                "objectID": format!("many{run}-{commit}"),
                "title": "alpha late",
            });
            manager
                .add_documents_sync("bench", vec![Document::from_json(&record).unwrap()])
                .await
                .unwrap();
            let start = Arc::new(Barrier::new(20));
            let searches: Vec<_> = (0..20)
                .map(|_| {
                    let (manager, start) = (Arc::clone(&manager), Arc::clone(&start));
                    std::thread::spawn(move || {
                        start.wait();
                        timed_search(&manager, "alpha")
                    })
                })
                .collect();
            let mut times: Vec<f64> = searches.into_iter().map(|s| s.join().unwrap()).collect();
            times.sort_by(f64::total_cmp);
            eprintln!(
                "TWENTY run {run} commit {commit} p50 {:.1} ms max {:.1} ms",
                times[10], times[19]
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR and --release"]
async fn searches_right_after_a_whole_index_merge_at_size() {
    for run in 1..=runs() {
        for at_once in [1, 10] {
            let (dir, _clone) = clone_fixture();
            let manager = IndexManager::new(&dir);
            manager.get_or_load("bench").unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            manager.compact_index_sync("bench").await.unwrap();
            let merged = Instant::now();
            let start = Arc::new(Barrier::new(2 * at_once + 1));
            let searches: Vec<_> = ["alpha", ""]
                .into_iter()
                .flat_map(|query| std::iter::repeat_n(query, at_once))
                .map(|query| {
                    let (manager, start) = (Arc::clone(&manager), Arc::clone(&start));
                    std::thread::spawn(move || {
                        start.wait();
                        (query, timed_search(&manager, query))
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(200).saturating_sub(merged.elapsed()));
            start.wait();
            let mut slowest: f64 = 0.0;
            for search in searches {
                let (query, ms) = search.join().unwrap();
                let kind = if query.is_empty() {
                    "empty"
                } else {
                    "one-word"
                };
                eprintln!("MERGE run {run} at_once {at_once} {kind} {ms:.1} ms");
                slowest = slowest.max(ms);
            }
            manager.graceful_shutdown().await;
            assert!(slowest <= LIMIT_MS, "a search took {slowest:.1} ms");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR and --release"]
async fn cold_open_and_first_search_at_size() {
    for run in 1..=runs() {
        let (dir, _clone) = clone_fixture();
        let started = Instant::now();
        let manager = IndexManager::new(&dir);
        manager.get_or_load("bench").unwrap();
        let open = started.elapsed().as_secs_f64() * 1e3;
        let first = timed_search(&manager, "alpha");
        eprintln!("OPEN run {run} open {open:.1} ms first-search {first:.1} ms");
        manager.graceful_shutdown().await;
        assert!(first <= LIMIT_MS, "the first search took {first:.1} ms");
    }
}
