//! Background rank builds: commits made during one start no further build;
//! at most the pool's slots run at once, and a busy index gives its slot up
//! between passes; a closed index's queued job is dropped; a panic frees
//! its slot; a refused segment is retried and a failed one is not.
use super::prepared::{
    fail_static_rank_builds_for_test, hold_static_rank_builds_over_for_test,
    panic_static_rank_builds_for_test, refuse_static_rank_builds_for_test, server_pool, BuildPool,
    HoldGuard,
};
use super::route::CollectorReason;
use super::static_ranks_tests::{
    brute_force, docs, missing_reason, ranked_settings, stored_index, wait_for_fast_key, WAIT,
};
use crate::index::Index;
use crate::index::SearchOptions;
use crate::IndexManager;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Opens a stored index of two 30-record segments cold, with every build of
/// a segment over 10 records held: the cold open's background build waits on
/// the first segment.
async fn held_open(base: &Path, tenant: &str) -> (Arc<IndexManager>, HoldGuard, Vec<Value>) {
    let batches: Vec<Vec<Value>> = (0..2)
        .map(|batch| {
            (0..30)
                .map(|i| json!({"objectID": format!("b{batch}r{i:02}"), "title": "anchor", "pop": i * 2 + batch}))
                .collect()
        })
        .collect();
    stored_index(base, tenant, &ranked_settings(&["desc(pop)"]), &batches).await;
    let hold = hold_static_rank_builds_over_for_test(tenant, 10);
    let manager = IndexManager::new(base);
    manager.get_or_load(tenant).unwrap();
    assert!(
        hold.wait_reached(WAIT),
        "the cold open never started a build"
    );
    (manager, hold, batches.concat())
}

/// The top five for "anchor", and the route of each ranked execution.
fn top_five(manager: &IndexManager, tenant: &str) -> (Vec<String>, Vec<&'static str>) {
    let opts = SearchOptions {
        limit: 5,
        ..Default::default()
    };
    let (result, reports) = crate::query::executor::capture_query_phase_reports(|| {
        manager
            .search_with_options(tenant, "anchor", &opts)
            .unwrap()
    });
    let ids = result
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect();
    let routes = reports
        .iter()
        .map(|report| report.ranking_route)
        .filter(|route| *route != "none")
        .collect();
    (ids, routes)
}

fn until(done: impl Fn() -> bool, failure: &str) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{failure}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_during_a_running_build_start_no_build_thread() {
    let temp = tempfile::TempDir::new().unwrap();
    let (manager, hold, mut bodies) = held_open(temp.path(), "commits").await;
    let index = manager.get_or_load("commits").unwrap();
    for i in 0..50 {
        let body = json!({"objectID": format!("c{i:02}"), "title": "anchor", "pop": 1000 + i});
        bodies.push(body.clone());
        tokio::time::timeout(WAIT, manager.add_documents_sync("commits", docs(&[body])))
            .await
            .expect("a commit waited for the held build")
            .unwrap();
    }
    assert_eq!(
        index.ranking_columns.background_thread_count(),
        1,
        "commits during a running build started build threads"
    );
    drop(hold);
    let settings = ranked_settings(&["desc(pop)"]);
    assert!(wait_for_fast_key(&manager, "commits", &settings));
    assert_eq!(index.ranking_columns.background_thread_count(), 1);
    let (ids, routes) = top_five(&manager, "commits");
    assert_eq!(ids, brute_force(&bodies, &[("pop", false)])[..5]);
    assert_eq!(routes, ["fast"]);
}

/// A missing array says why: running, never coming (an attribute no
/// settings configure), failed, refused, or unsupported values (the last
/// three are pinned in static_ranks_tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_array_names_its_cause() {
    let temp = tempfile::TempDir::new().unwrap();
    let (manager, hold, _) = held_open(temp.path(), "causes").await;
    assert_eq!(
        missing_reason(&manager, "causes", &ranked_settings(&["desc(pop)"])),
        Some(CollectorReason::RanksBuilding)
    );
    let unconfigured = ranked_settings(&["desc(pop)", "asc(title)"]);
    assert_eq!(
        missing_reason(&manager, "causes", &unconfigured),
        Some(CollectorReason::RanksUnbuilt)
    );
    drop(hold);
    assert!(wait_for_fast_key(
        &manager,
        "causes",
        &ranked_settings(&["desc(pop)"])
    ));
    assert_eq!(
        missing_reason(&manager, "causes", &unconfigured),
        Some(CollectorReason::RanksUnbuilt)
    );
}

/// Two 30-record segments ranked by `desc(pop)`, stored and closed.
async fn two_segments(base: &Path, tenant: &str) -> Vec<Value> {
    let batches: Vec<Vec<Value>> = (0..2)
        .map(|batch| {
            (0..30)
                .map(|i| json!({"objectID": format!("b{batch}r{i:02}"), "title": "anchor", "pop": i * 2 + batch}))
                .collect()
        })
        .collect();
    stored_index(base, tenant, &ranked_settings(&["desc(pop)"]), &batches).await;
    batches.concat()
}

/// `tenant` stored as two 30-record segments, opened without a manager (so
/// nothing builds yet) and set to take its build slots from `pool`.
async fn opened_in(base: &Path, tenant: &str, pool: &Arc<BuildPool>) -> Index {
    two_segments(base, tenant).await;
    let index = Index::open(base.join(tenant)).unwrap();
    index.ranking_columns.use_build_pool(Arc::clone(pool));
    index
}

fn ready(index: &Index) -> bool {
    index
        .ranking_columns
        .ready_for_test(&["pop"], index.reader())
}

fn idle(pool: &BuildPool) -> bool {
    let (running, waiting, _) = pool.snapshot();
    running == 0 && waiting == 0
}

#[test]
fn every_index_has_its_own_pool_in_tests() {
    let (a, b) = (
        super::RankingColumnsCache::default(),
        super::RankingColumnsCache::default(),
    );
    assert!(!Arc::ptr_eq(&a.build_pool(), &b.build_pool()));
}

/// The pool a server's indexes take outside unit tests: one for the whole
/// process, with half the CPUs' slots and at least one.
#[test]
fn a_server_shares_one_pool_of_half_the_cpus() {
    assert!(Arc::ptr_eq(&server_pool(), &server_pool()));
    let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
    assert_eq!(server_pool().slots(), (cpus / 2).max(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn indexes_sharing_a_pool_build_at_most_its_slot_count_at_once() {
    let temp = tempfile::TempDir::new().unwrap();
    let pool = BuildPool::new(2);
    let mut indexes = Vec::new();
    let mut holds = Vec::new();
    for i in 0..4 {
        let tenant = format!("slots{i}");
        indexes.push(opened_in(temp.path(), &tenant, &pool).await);
        holds.push(hold_static_rank_builds_over_for_test(&tenant, 10));
    }
    for index in &indexes {
        index.unbuilt_ranks().spawn();
    }
    let (running, waiting, _) = pool.snapshot();
    assert_eq!((running, waiting), (2, 2), "two run, two wait for a slot");
    let reached = || {
        holds
            .iter()
            .filter(|hold| hold.wait_reached(Duration::ZERO))
            .count()
    };
    until(|| reached() == 2, "the slots never filled");
    // The other two are still queued, not merely late.
    assert_eq!(pool.snapshot().1, 2);
    drop(holds);
    for index in &indexes {
        until(|| ready(index), "an index never built after waiting");
    }
    until(|| idle(&pool), "the pool never went idle");
    assert_eq!(pool.snapshot().2.most_running, 2);
}

/// With one slot, an index whose build keeps getting reruns queued (a bulk
/// import's merges) goes to the back of the queue after each pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_index_gives_up_its_slot_between_passes() {
    let temp = tempfile::TempDir::new().unwrap();
    let pool = BuildPool::new(1);
    let busy = opened_in(temp.path(), "busy", &pool).await;
    let other = opened_in(temp.path(), "other", &pool).await;
    let hold = hold_static_rank_builds_over_for_test("busy", 10);
    busy.unbuilt_ranks().spawn();
    assert!(hold.wait_reached(WAIT));
    other.unbuilt_ranks().spawn();
    // A commit during the held pass queues a rerun on it.
    busy.unbuilt_ranks().spawn();
    assert!(busy.ranking_columns.background_rerun_queued());
    drop(hold);
    until(|| idle(&pool), "the pool never went idle");
    assert_eq!(pool.snapshot().2.passes, ["busy", "other", "busy"]);
    assert!(ready(&busy) && ready(&other));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_job_of_a_closed_index_is_dropped_unrun() {
    let temp = tempfile::TempDir::new().unwrap();
    let pool = BuildPool::new(1);
    let open = opened_in(temp.path(), "open", &pool).await;
    let closed = opened_in(temp.path(), "closed", &pool).await;
    let hold = hold_static_rank_builds_over_for_test("open", 10);
    let closed_hold = hold_static_rank_builds_over_for_test("closed", 10);
    open.unbuilt_ranks().spawn();
    assert!(hold.wait_reached(WAIT));
    closed.unbuilt_ranks().spawn();
    drop(closed);
    drop(hold);
    until(|| idle(&pool), "the pool never went idle");
    let log = pool.snapshot().2;
    assert_eq!(log.passes, ["open"]);
    assert_eq!(log.dropped, 1);
    assert!(!closed_hold.wait_reached(Duration::ZERO));
    assert!(ready(&open));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_job_panics_its_slot_runs_the_next_job() {
    let temp = tempfile::TempDir::new().unwrap();
    let pool = BuildPool::new(1);
    let panicking = opened_in(temp.path(), "panicking", &pool).await;
    let next = opened_in(temp.path(), "next", &pool).await;
    let hold = hold_static_rank_builds_over_for_test("panicking", 10);
    panicking.unbuilt_ranks().spawn();
    assert!(hold.wait_reached(WAIT));
    next.unbuilt_ranks().spawn();
    let fault = panic_static_rank_builds_for_test("panicking");
    drop(hold);
    until(|| ready(&next), "the next job never ran after the panic");
    until(|| idle(&pool), "the slot was not returned");
    assert!(fault.count() > 0);
    assert!(!ready(&panicking));
}

/// Pinned rule: a build error stores `RanksFailed`, which no later pass
/// retries (a merge's new segment is built afresh). A panic stores nothing,
/// so the next pass retries it. Results stay exact either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_build_is_kept_and_a_panicked_build_is_retried_by_the_next_commit() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(pop)"]);
    for (tenant, panics) in [("failed", false), ("panicked", true)] {
        let mut bodies = two_segments(temp.path(), tenant).await;
        let fault = if panics {
            panic_static_rank_builds_for_test(tenant)
        } else {
            fail_static_rank_builds_for_test(tenant)
        };
        let manager = IndexManager::new(temp.path());
        let index = manager.get_or_load(tenant).unwrap();
        let pool = index.ranking_columns.build_pool();
        until(|| idle(&pool), "the faulted build never ended");
        assert!(fault.count() > 0, "the fault was never injected");
        drop(fault);
        let after_fault = if panics {
            CollectorReason::RanksUnbuilt
        } else {
            CollectorReason::RanksFailed
        };
        assert_eq!(
            missing_reason(&manager, tenant, &settings),
            Some(after_fault)
        );

        let jobs = index.ranking_columns.background_thread_count();
        let body = json!({"objectID": "late", "title": "anchor", "pop": 1000});
        bodies.push(body.clone());
        manager
            .add_documents_sync(tenant, docs(&[body]))
            .await
            .unwrap();
        if panics {
            assert!(wait_for_fast_key(&manager, tenant, &settings));
        } else {
            // The commit built its own segment inline and started no job, so
            // nothing will retry the failed segments.
            assert_eq!(index.ranking_columns.background_thread_count(), jobs);
            assert!(idle(&pool));
            assert_eq!(
                missing_reason(&manager, tenant, &settings),
                Some(CollectorReason::RanksFailed)
            );
        }
        let (ids, _) = top_five(&manager, tenant);
        assert_eq!(
            ids,
            brute_force(&bodies, &[("pop", false)])[..5],
            "{tenant}"
        );
    }
}

/// A memory refusal is retried by the next pass: once memory is free, the
/// next commit's build makes the arrays and searches take the fast key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_segment_is_built_by_the_next_commit_once_memory_is_free() {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = ranked_settings(&["desc(pop)"]);
    let mut bodies = two_segments(temp.path(), "refused").await;
    let refusal = refuse_static_rank_builds_for_test("refused");
    let manager = IndexManager::new(temp.path());
    let index = manager.get_or_load("refused").unwrap();
    until(
        || idle(&index.ranking_columns.build_pool()),
        "the refused build never ended",
    );
    assert!(refusal.count() > 0);
    assert_eq!(
        missing_reason(&manager, "refused", &settings),
        Some(CollectorReason::RanksRefused)
    );
    drop(refusal);
    let body = json!({"objectID": "late", "title": "anchor", "pop": 1000});
    bodies.push(body.clone());
    manager
        .add_documents_sync("refused", docs(&[body]))
        .await
        .unwrap();
    assert!(wait_for_fast_key(&manager, "refused", &settings));
    let (ids, routes) = top_five(&manager, "refused");
    assert_eq!(ids, brute_force(&bodies, &[("pop", false)])[..5]);
    assert_eq!(routes, ["fast"]);
}
