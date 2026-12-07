//! A search waiting for a background build stops as soon as the build ends,
//! also when the end stores nothing for the segment it waits on: a pass that
//! panicked, or a pass whose reader lacked the segment (a newer searcher's).
use super::{Background, BuildPool};
use crate::index::manager::ranking::route::CollectorReason;
use crate::index::manager::ranking::static_ranks_tests::{ranked_settings, stored_index};
use crate::index::Index;
use serde_json::json;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(20);

/// `built`: an index whose one segment has its arrays. `other`: an index
/// whose segment none of `built`'s builds reaches.
async fn built_and_other(base: &std::path::Path) -> (Index, Index) {
    for tenant in ["built", "other"] {
        let record = json!({"objectID": "a", "title": "anchor", "pop": 1});
        stored_index(
            base,
            tenant,
            &ranked_settings(&["desc(pop)"]),
            &[vec![record]],
        )
        .await;
    }
    let built = Index::open(base.join("built")).unwrap();
    built.unbuilt_ranks().build();
    (built, Index::open(base.join("other")).unwrap())
}

/// Marks a background build of `pop` as started on `index`, as `spawn` does,
/// and starts a search waiting in `lookup` for `other`'s segment.
fn waiting_search(index: &Index, other: &Index) -> JoinHandle<(Option<CollectorReason>, Duration)> {
    index.ranking_columns.state.lock().unwrap().background = Some(Background {
        fields: ["pop".to_string()].into(),
        queued: None,
    });
    let cache = Arc::clone(&index.ranking_columns);
    let searcher = other.reader().searcher();
    let search = std::thread::spawn(move || {
        let started = Instant::now();
        let until = Some(started + BOUND);
        let found = cache.lookup(&["pop".into()], searcher.segment_readers(), until);
        (found.unwrap().err(), started.elapsed())
    });
    // Counted under the cache lock just before the sleep, which releases it:
    // once the count shows, any wake that takes the lock finds it asleep.
    let deadline = Instant::now() + BOUND;
    while index.ranking_columns.lookups_slept() == 0 {
        assert!(Instant::now() < deadline, "the search never went to sleep");
        std::thread::sleep(Duration::from_millis(1));
    }
    search
}

fn assert_woken(search: JoinHandle<(Option<CollectorReason>, Duration)>) {
    let (reason, took) = search.join().unwrap();
    assert_eq!(reason, Some(CollectorReason::RanksUnbuilt));
    assert!(
        took < BOUND / 4,
        "the search slept {took:?} after the build ended"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_that_panicked_wakes_its_waiting_searches() {
    let temp = tempfile::TempDir::new().unwrap();
    let (built, other) = built_and_other(temp.path()).await;
    let search = waiting_search(&built, &other);
    // What a panicking pass's `Running` guard runs, after its claims.
    built.ranking_columns.end_background();
    assert_woken(search);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_without_the_segment_wakes_its_waiting_searches() {
    let temp = tempfile::TempDir::new().unwrap();
    let (built, other) = built_and_other(temp.path()).await;
    let search = waiting_search(&built, &other);
    // A pass over a reader that lacks the segment, with nothing to build:
    // no claim is taken or released.
    let pool = BuildPool::new(1);
    assert!(built.unbuilt_ranks().run_background(&pool).is_none());
    assert_woken(search);
}
