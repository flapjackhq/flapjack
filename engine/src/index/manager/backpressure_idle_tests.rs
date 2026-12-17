//! Admission over real committed inventories, including recovery's abandoned merge.
#![cfg(feature = "axum-support")]
use super::*;
use crate::index::write_queue::{backpressure, segment_observation::observe_segments};
use axum::response::IntoResponse;
use std::sync::{Condvar, Mutex, Weak};
use tantivy::directory::{
    error::{DeleteError, LockError, OpenReadError, OpenWriteError},
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle,
    WritePtr,
};

fn seed_segments(path: &Path, counts: &[usize]) -> Arc<Index> {
    let index = Index::create_in_dir(path).unwrap();
    // One indexing thread keeps each committed segment exactly the captured
    // size. This bounded fixture buffer does not change the engine's budget.
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 128_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let mut id = 0;
    for count in counts {
        for _ in 0..*count {
            let document = Document {
                id: format!("seed-{id:07}"),
                fields: HashMap::new(),
            };
            writer
                .add_document(index.converter().to_tantivy(&document, None).unwrap())
                .unwrap();
            id += 1;
        }
        writer.commit().unwrap();
    }
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    let mut actual = observe_segments(&index)
        .unwrap()
        .per_segment_doc_counts
        .into_values()
        .collect::<Vec<_>>();
    let mut expected = counts.iter().map(|n| *n as u64).collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        actual, expected,
        "the real committed inventory must match the captured shape"
    );
    Arc::new(index)
}

fn idle_window(root: &Path, index: &Index) {
    for _ in 0..5 {
        backpressure::age_observations_for_test(root, "source");
        // Five real inventory observations model the 0/30/60/90/120s ticks;
        // the separate runtime control waits the actual 120 seconds.
        backpressure::record_observation_result_for_test(root, "source", observe_segments(index))
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn idle_write_real_captured_eleven_segment_shape_admits_its_first_write() {
    let root = TempDir::new().unwrap();
    let counts = [
        142848, 142848, 102176, 102176, 22816, 18848, 18848, 18848, 15872, 15872, 3968,
    ];
    let seeded = seed_segments(&root.path().join("source"), &counts);
    drop(seeded);
    let manager = IndexManager::new(root.path());
    let index = manager.get_or_load("source").unwrap();
    idle_window(root.path(), &index);
    manager
        .add_documents_sync(
            "source",
            vec![write_queue_test_document("first", "accepted")],
        )
        .await
        .expect("an unchanged real eleven-segment index must admit its first write");
    assert_document_title(&manager, "source", "first", "accepted");
    assert_eq!(
        manager.search("source", "", None, None, 0).unwrap().total,
        605121
    );
    manager.graceful_shutdown().await;
}

#[derive(Clone)]
struct RecoveryMergeDirectory {
    inner: MmapDirectory,
    gate: Arc<(Mutex<bool>, Condvar)>,
    entered: mpsc::Sender<()>,
    first: Arc<AtomicBool>,
    waiting: Arc<AtomicBool>,
    readers: Arc<Mutex<Vec<Weak<dyn FileHandle>>>>,
}
impl std::fmt::Debug for RecoveryMergeDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RecoveryMergeDirectory")
            .field(&self.inner)
            .finish()
    }
}
fn merge_thread() -> bool {
    std::thread::current()
        .name()
        .is_some_and(|n| n.starts_with("merge_thread_"))
}
impl Directory for RecoveryMergeDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<Arc<dyn FileHandle>, OpenReadError> {
        let handle = self.inner.get_file_handle(path)?;
        if merge_thread() && !*self.gate.0.lock().unwrap() {
            self.readers.lock().unwrap().push(Arc::downgrade(&handle));
        }
        Ok(handle)
    }
    fn delete(&self, path: &Path) -> std::result::Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> std::result::Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> std::result::Result<WritePtr, OpenWriteError> {
        if merge_thread() && !self.first.swap(true, AtomicOrdering::SeqCst) {
            self.waiting.store(true, AtomicOrdering::SeqCst);
            self.entered.send(()).unwrap();
            let (released, timeout) = self
                .gate
                .1
                .wait_timeout_while(
                    self.gate.0.lock().unwrap(),
                    Duration::from_secs(20),
                    |released| !*released,
                )
                .unwrap();
            self.waiting.store(false, AtomicOrdering::SeqCst);
            assert!(
                !timeout.timed_out() && *released,
                "recovery merge gate was not released"
            );
        }
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> std::result::Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn acquire_lock(&self, lock: &Lock) -> std::result::Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn idle_write_after_real_oplog_recovery_starts_its_own_merge() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("source");
    drop(seed_segments(&path, &[1; 13]));
    let (entered, entering) = mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let readers = Arc::new(Mutex::new(Vec::new()));
    let directory = RecoveryMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        gate: gate.clone(),
        entered,
        first: Arc::new(AtomicBool::new(false)),
        waiting: Arc::new(AtomicBool::new(false)),
        readers: readers.clone(),
    };
    let mut index = Index::open(&path).unwrap();
    index.inner = tantivy::Index::open(directory).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let index = Arc::new(index);
    let oplog =
        crate::index::oplog::OpLog::open(&path.join("oplog"), "source", "recovery-test").unwrap();
    oplog
        .append_batch(&[("delete".into(), serde_json::json!({"objectID":"absent"}))])
        .unwrap();
    drop(oplog);
    let manager = IndexManager::new_with_node_id(root.path(), "recovery-test");
    // Run the production load's recovery owner. Its normal writer drops on
    // return, cancelling publication of the real merge held at its first output.
    manager.recover_from_oplog("source", &index, &path).unwrap();
    entering.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(!readers.lock().unwrap().is_empty());
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    let deadline = Instant::now() + Duration::from_secs(10);
    while readers
        .lock()
        .unwrap()
        .iter()
        .any(|reader| reader.strong_count() != 0)
    {
        assert!(
            Instant::now() < deadline,
            "the cancelled recovery merge retained its inputs"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let metas = index.inner().searchable_segment_metas().unwrap();
    assert_eq!(metas.len(), 13);
    use tantivy::merge_policy::MergePolicy;
    assert!(!tantivy::merge_policy::LogMergePolicy::default()
        .compute_merge_candidates(&metas)
        .is_empty());
    assert_eq!(crate::index::oplog::read_committed_seq(&path), 1);
    manager.cache_loaded_index("source", index.clone());
    idle_window(root.path(), &index);
    manager
        .add_documents_sync(
            "source",
            vec![write_queue_test_document("first", "after recovery")],
        )
        .await
        .expect("an unchanged candidate left by recovery must admit the first write");
    assert_document_title(&manager, "source", "first", "after recovery");
    manager.graceful_shutdown().await;
    assert!(
        index.inner().searchable_segment_metas().unwrap().len() < 13,
        "the admitted write's commit must merge the backlog without a test merge call"
    );
}

struct HeldMergeRelease(Arc<(Mutex<bool>, Condvar)>);
impl Drop for HeldMergeRelease {
    fn drop(&mut self) {
        *self.0 .0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.0 .1.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn idle_write_held_large_merge_effective_backlog_admits_without_pause() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("source");
    let mut counts = vec![65_640; 8];
    counts.extend([20_000; 4]);
    drop(seed_segments(&path, &counts));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, entering) = mpsc::channel();
    let waiting = Arc::new(AtomicBool::new(false));
    let directory = RecoveryMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        gate: gate.clone(),
        entered,
        first: Arc::new(AtomicBool::new(false)),
        waiting: waiting.clone(),
        readers: Arc::new(Mutex::new(Vec::new())),
    };
    // Isolate this writer from other tests' global-budget handoff waiters.
    // The budget parameters are unchanged; only the fixture owns this budget.
    let mut index = Index::open_with_budget(
        &path,
        Arc::new(MemoryBudget::new(MemoryBudgetConfig::default())),
    )
    .unwrap();
    index.inner = tantivy::Index::open(directory).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let index = Arc::new(index);
    let manager = IndexManager::new(root.path());
    // Release on panic before the manager drops and drains its writer.
    let release = HeldMergeRelease(gate.clone());
    manager.cache_loaded_index("source", index.clone());
    manager
        .add_documents_sync("source", vec![write_queue_test_document("warm", "steady")])
        .await
        .unwrap();
    entering.recv_timeout(Duration::from_secs(10)).unwrap();
    let mut snapshots = Vec::new();
    for n in 0..3 {
        manager
            .add_documents_sync(
                "source",
                vec![write_queue_test_document(&format!("steady-{n}"), "steady")],
            )
            .await
            .unwrap();
        let observed = observe_segments(&index).unwrap();
        assert_eq!(observed.live_segment_count, 14 + n);
        assert!(
            observed.has_merge_candidate,
            "the observer still includes the running large merge's inputs"
        );
        snapshots.push(observed);
    }
    // The window must form at the latest count, not retain a smaller peak
    // from the worker's warm-up sample. Keep its real sampling clock intact.
    backpressure::reset_observation_history_for_test(root.path(), "source");
    for snapshot in snapshots {
        backpressure::age_observations_for_test(root.path(), "source");
        backpressure::record_observation_result_for_test(root.path(), "source", Ok(snapshot))
            .unwrap();
    }
    let artifact: serde_json::Value = serde_json::from_slice(
        &std::fs::read(backpressure::pause_artifact_path(root.path(), "source")).unwrap(),
    )
    .unwrap();
    assert_eq!(artifact["decision"], "admit");
    let samples = artifact["observations"].as_array().unwrap();
    assert_eq!(
        samples
            .iter()
            .map(|sample| sample["live_segment_count"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [14, 15, 16]
    );
    assert_eq!(
        samples
            .iter()
            .map(|sample| sample["effective_segment_count"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [7, 8, 9]
    );
    assert!(!backpressure::tenant_is_paused_for_test(
        root.path(),
        "source"
    ));
    let started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(20),
        manager.add_documents_sync(
            "source",
            vec![write_queue_test_document("probe", "accepted")],
        ),
    )
    .await
    .expect("the probe stalled while the fixture held the merge")
    .expect("a first write must admit when the held merge leaves effective backlog at the ceiling");
    {
        // The release bit alone stays false after a gate timeout. Check the
        // waiter too, under its mutex, so an expired merge cannot pass.
        let held = gate.0.lock().unwrap();
        assert!(
            !*held && waiting.load(AtomicOrdering::SeqCst),
            "the write must answer before the held merge resumes, including on gate timeout"
        );
    }
    eprintln!(
        "held-merge probe answered after {:.3}s",
        started.elapsed().as_secs_f64()
    );
    assert_document_title(&manager, "source", "probe", "accepted");
    assert_eq!(
        manager.search("source", "", None, None, 0).unwrap().total,
        605125
    );
    drop(release);
    manager.graceful_shutdown().await;
}

async fn assert_real_policy_backlog(reject_while_held: bool) {
    let root = TempDir::new().unwrap();
    let path = root.path().join("source");
    let counts = [
        102176, 102176, 102176, 102176, 102176, 18848, 11904, 11904, 11904, 11904, 11904, 11904,
        3968,
    ];
    drop(seed_segments(&path, &counts));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, entering) = mpsc::channel();
    let directory = RecoveryMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        gate: gate.clone(),
        entered,
        first: Arc::new(AtomicBool::new(false)),
        waiting: Arc::new(AtomicBool::new(false)),
        readers: Arc::new(Mutex::new(Vec::new())),
    };
    let mut index = Index::open(&path).unwrap();
    index.inner = tantivy::Index::open(directory).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let index = Arc::new(index);
    let manager = IndexManager::new(root.path());
    let release = HeldMergeRelease(gate);
    manager.cache_loaded_index("source", index.clone());
    let mut writer = index.writer().unwrap();
    let policy = writer.get_merge_policy();
    assert!(policy
        .compute_merge_candidates(&index.inner().searchable_segment_metas().unwrap())
        .is_empty());
    for n in 0..9 {
        index
            .add_document(
                &mut writer,
                write_queue_test_document(&format!("backlog-{n}"), "growing"),
            )
            .unwrap();
        writer.commit().unwrap();
        assert_eq!(observe_segments(&index).unwrap().live_segment_count, 14 + n);
        if n == 6 {
            entering.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        if n >= 6 {
            assert!(!policy
                .compute_merge_candidates(&index.inner().searchable_segment_metas().unwrap())
                .is_empty());
        }
        if n >= 6 || (reject_while_held && n == 5) {
            backpressure::age_observations_for_test(root.path(), "source");
            backpressure::record_observation_result_for_test(
                root.path(),
                "source",
                observe_segments(&index),
            )
            .unwrap();
        }
        if reject_while_held && n == 7 {
            assert!(
                !backpressure::tenant_is_paused_for_test(root.path(), "source"),
                "a window with one policy-settled sample cannot form a pause"
            );
        }
    }
    index.reload().unwrap().build();
    assert_eq!(observe_segments(&index).unwrap().live_segment_count, 22);
    if reject_while_held {
        let mut admission_time = Duration::ZERO;
        let mut fixture_commit_time = Duration::ZERO;
        for attempt in 0..3 {
            // The latest ruling distinguishes real growth from a plateau
            // during an in-flight merge. Keep every negative attempt growing.
            index
                .add_document(
                    &mut writer,
                    write_queue_test_document(&format!("live-growth-{attempt}"), "growing"),
                )
                .unwrap();
            let commit_started = Instant::now();
            writer.commit().unwrap();
            fixture_commit_time += commit_started.elapsed();
            assert_eq!(
                observe_segments(&index).unwrap().live_segment_count,
                23 + attempt
            );
            let admission_started = Instant::now();
            let result =
                manager.add_documents("source", vec![write_queue_test_document("first", "later")]);
            admission_time += admission_started.elapsed();
            assert!(
                result.is_err(),
                "real held backlog admission {attempt}: {result:?}"
            );
            let response = result.unwrap_err().into_response();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(response.headers()["retry-after"], "1");
        }
        // Keep the original one-second budget for the three admission calls;
        // durable fixture commits that create real growth are setup, not refusals.
        eprintln!("three growing-backlog admissions: {admission_time:?}; three fixture commits: {fixture_commit_time:?}");
        assert!(admission_time < Duration::from_secs(1));
    }
    let held_count = observe_segments(&index).unwrap().live_segment_count;
    drop(release);
    writer.wait_merging_threads().unwrap();
    let metas = index.inner().searchable_segment_metas().unwrap();
    assert!(
        metas.len() < held_count && metas.len() > 9,
        "the natural merge must finish above the total ceiling: {}",
        metas.len()
    );
    assert!(policy.compute_merge_candidates(&metas).is_empty());
    manager
        .add_documents_sync(
            "source",
            vec![write_queue_test_document("first", "after merge")],
        )
        .await
        .expect("a policy-settled index must clear a stale pause on its first write");
    assert_document_title(&manager, "source", "first", "after merge");
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn idle_write_growing_real_inventory_still_refuses_with_retry_after() {
    assert_real_policy_backlog(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn idle_write_resamples_a_completed_merge_before_its_first_refusal() {
    assert_real_policy_backlog(false).await;
}

// ── Compaction over a running background merge ──

/// Holds the first merge thread (a background merge) at its first output
/// file, and any other merge thread that starts while that one is still held,
/// so a test decides which of two overlapping merges ends first. Once the
/// background gate is open nothing more is held. With `fail_merges` set,
/// every merge output fails to open instead.
#[derive(Clone)]
struct OverlappingMergeDirectory {
    inner: MmapDirectory,
    background: Arc<(Mutex<bool>, Condvar)>,
    overlapping: Arc<(Mutex<bool>, Condvar)>,
    entered: mpsc::Sender<&'static str>,
    held_threads: Arc<Mutex<Vec<String>>>,
    fail_merges: Arc<AtomicBool>,
    // Segment ids that merge threads wrote: one per merge that produced output.
    merge_outputs: Arc<Mutex<BTreeSet<String>>>,
}
impl std::fmt::Debug for OverlappingMergeDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("OverlappingMergeDirectory")
            .field(&self.inner)
            .finish()
    }
}
fn wait_for_gate(gate: &(Mutex<bool>, Condvar), which: &str) {
    let (released, timeout) = gate
        .1
        .wait_timeout_while(
            gate.0.lock().unwrap(),
            Duration::from_secs(20),
            |released| !*released,
        )
        .unwrap();
    assert!(
        !timeout.timed_out() && *released,
        "{which} merge gate was not released"
    );
}
fn open_gate(gate: &(Mutex<bool>, Condvar)) {
    *gate.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    gate.1.notify_all();
}
impl Directory for OverlappingMergeDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }
    fn delete(&self, path: &Path) -> std::result::Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> std::result::Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> std::result::Result<WritePtr, OpenWriteError> {
        if merge_thread() {
            if self.fail_merges.load(AtomicOrdering::SeqCst) {
                return Err(OpenWriteError::wrap_io_error(
                    std::io::Error::other("injected merge write failure"),
                    path.to_path_buf(),
                ));
            }
            let segment = path.to_string_lossy();
            let segment = segment.split('.').next().unwrap_or_default().to_string();
            self.merge_outputs.lock().unwrap().insert(segment);
            let name = std::thread::current().name().unwrap().to_string();
            let gate = {
                let mut held = self.held_threads.lock().unwrap();
                if held.contains(&name) {
                    None
                } else if held.is_empty() {
                    held.push(name);
                    Some(("background", &self.background))
                } else if !*self.background.0.lock().unwrap() {
                    held.push(name);
                    Some(("overlapping", &self.overlapping))
                } else {
                    None
                }
            };
            if let Some((which, gate)) = gate {
                self.entered.send(which).unwrap();
                wait_for_gate(gate, which);
            }
        }
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> std::result::Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn acquire_lock(&self, lock: &Lock) -> std::result::Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

/// A real index of `counts`-sized committed segments, loaded into a manager
/// through the gated directory with its own writer budget.
fn overlapping_merge_fixture(
    root: &TempDir,
    counts: &[usize],
) -> (
    Arc<IndexManager>,
    Arc<Index>,
    OverlappingMergeDirectory,
    mpsc::Receiver<&'static str>,
) {
    let path = root.path().join("source");
    drop(seed_segments(&path, counts));
    let (entered, entering) = mpsc::channel();
    let directory = OverlappingMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        background: Arc::new((Mutex::new(false), Condvar::new())),
        overlapping: Arc::new((Mutex::new(false), Condvar::new())),
        entered,
        held_threads: Arc::new(Mutex::new(Vec::new())),
        fail_merges: Arc::new(AtomicBool::new(false)),
        merge_outputs: Arc::new(Mutex::new(BTreeSet::new())),
    };
    let mut index = Index::open_with_budget(
        &path,
        Arc::new(MemoryBudget::new(MemoryBudgetConfig::default())),
    )
    .unwrap();
    index.inner = tantivy::Index::open(directory.clone()).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let index = Arc::new(index);
    let manager = IndexManager::new(root.path());
    manager.cache_loaded_index("source", index.clone());
    (manager, index, directory, entering)
}

async fn terminal_status(manager: &IndexManager, task_id: &str) -> TaskStatus {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = manager.get_task(task_id).unwrap().status;
        if matches!(status, TaskStatus::Succeeded | TaskStatus::Failed(_)) {
            return status;
        }
        assert!(Instant::now() < deadline, "task {task_id} never finished");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A forced compaction issued while a background merge runs over the same
/// segments: if both merges run, the one that ends second finds its inputs
/// gone and fails, which stopped the index's write worker, so every later
/// save answered "Write queue full" until a restart. The compaction must
/// finish, merging what the background merge left, and the next save must be
/// accepted and searchable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn compaction_racing_a_background_merge_keeps_the_write_worker() {
    let root = TempDir::new().unwrap();
    // Two segments above the policy's 10,000-document floor sit in a level of
    // their own that the background merge does not cover, so the compaction
    // still has segments to merge after the background merge publishes.
    let mut counts = vec![20_000, 20_000];
    counts.extend([1; 8]);
    let (manager, index, directory, entering) = overlapping_merge_fixture(&root, &counts);
    // Open both gates on panic, before the manager drops and drains.
    let _release = (
        HeldMergeRelease(directory.background.clone()),
        HeldMergeRelease(directory.overlapping.clone()),
    );
    // The ninth small segment completes the merge policy's candidate; that
    // background merge is held at its first output.
    manager
        .add_documents_sync("source", vec![write_queue_test_document("warm", "before")])
        .await
        .unwrap();
    assert_eq!(
        entering.recv_timeout(Duration::from_secs(10)).unwrap(),
        "background"
    );
    assert_eq!(index.inner().searchable_segment_ids().unwrap().len(), 11);

    let compaction = manager.compact_index("source").unwrap();
    wait_for_task_processing(&manager, &compaction.id).await;
    // On main the forced merge starts now, over the held merge's segments,
    // and is held at its own first output.
    let overlapped = entering.recv_timeout(Duration::from_secs(3));
    open_gate(&directory.background);
    // Let the background merge publish first, so an overlapping forced merge
    // is the one that ends second.
    let deadline = Instant::now() + Duration::from_secs(10);
    while index.inner().searchable_segment_ids().unwrap().len() == 11 {
        assert!(
            Instant::now() < deadline,
            "the background merge never ended"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    open_gate(&directory.overlapping);
    let compacted = terminal_status(&manager, &compaction.id).await;

    let saved = tokio::time::timeout(
        Duration::from_secs(10),
        manager.add_documents_sync(
            "source",
            vec![write_queue_test_document("after", "compacted")],
        ),
    )
    .await;
    assert!(
        matches!(saved, Ok(Ok(()))),
        "a save after the compaction must be accepted; got {saved:?} (compaction {compacted:?})"
    );
    assert_document_title(&manager, "source", "after", "compacted");
    assert_eq!(
        manager.search("source", "", None, None, 0).unwrap().total,
        40_010
    );
    assert_eq!(compacted, TaskStatus::Succeeded);
    // Two merges wrote output: the background merge of the small segments and
    // the compaction's own merge of what that left (the two large segments
    // and the background output), so the compaction did merge after its wait.
    assert_eq!(directory.merge_outputs.lock().unwrap().len(), 2);
    assert_eq!(
        observe_segments(&index).unwrap().live_segment_count,
        2,
        "the compaction left one segment; the save added one"
    );
    assert!(
        overlapped.is_err(),
        "the compaction started a merge over segments a background merge was merging"
    );
    manager.graceful_shutdown().await;
}

/// A compaction whose merge fails for another reason (here its output file
/// cannot be opened, as when the disk is full) fails its task with that
/// error. A compaction changes no records, so the write worker carries on:
/// the next save is accepted and found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn compaction_whose_merge_fails_keeps_the_write_worker() {
    let root = TempDir::new().unwrap();
    let (manager, _index, directory, _entering) = overlapping_merge_fixture(&root, &[1, 1]);
    directory.fail_merges.store(true, AtomicOrdering::SeqCst);

    let compaction = manager.compact_index("source").unwrap();
    let compacted = terminal_status(&manager, &compaction.id).await;
    match &compacted {
        TaskStatus::Failed(message) => assert!(
            message.contains("injected merge write failure"),
            "unexpected failure: {message}"
        ),
        other => panic!("the compaction must fail; got {other:?}"),
    }
    directory.fail_merges.store(false, AtomicOrdering::SeqCst);
    let saved = tokio::time::timeout(
        Duration::from_secs(10),
        manager.add_documents_sync(
            "source",
            vec![write_queue_test_document("after", "accepted")],
        ),
    )
    .await;
    assert!(
        matches!(saved, Ok(Ok(()))),
        "a save after a failed compaction must be accepted; got {saved:?}"
    );
    assert_document_title(&manager, "source", "after", "accepted");
    assert_eq!(
        manager.search("source", "", None, None, 0).unwrap().total,
        3
    );
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn reader_pieces_real_commit_merge_idle_close_preserves_the_reader_gap() {
    use crate::index::write_queue::gather_write_queue_phase_metric_families;
    if std::env::var_os("FJ_READER_GAP_CHILD").is_none() {
        // This tests reader/merge ownership, not the selected 30s idle policy.
        // A child keeps its short idle interval independent of other tests'
        // process-wide overrides; default policy has its own runtime controls.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "index::manager::tests::idle_write_tests::reader_pieces_real_commit_merge_idle_close_preserves_the_reader_gap",
                "--nocapture",
            ])
            .env("FJ_READER_GAP_CHILD", "1")
            .env("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "100")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
        return;
    }
    let root = TempDir::new().unwrap();
    let tenant = format!("reader_idle_{}", uuid::Uuid::new_v4().simple());
    let path = root.path().join(&tenant);
    drop(seed_segments(&path, &[1; 8]));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, entering) = mpsc::channel();
    let directory = RecoveryMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        gate: gate.clone(),
        entered,
        first: Arc::new(AtomicBool::new(false)),
        waiting: Arc::new(AtomicBool::new(false)),
        readers: Arc::new(Mutex::new(Vec::new())),
    };
    let mut index = Index::open_with_budget(
        &path,
        Arc::new(MemoryBudget::new(MemoryBudgetConfig::default())),
    )
    .unwrap();
    index.inner = tantivy::Index::open(directory).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let index = Arc::new(index);
    let manager = IndexManager::new(root.path());
    let release = HeldMergeRelease(gate);
    manager.cache_loaded_index(&tenant, index.clone());
    manager
        .add_documents_sync(
            &tenant,
            vec![write_queue_test_document("last", "last write")],
        )
        .await
        .unwrap();
    entering.recv_timeout(Duration::from_secs(10)).unwrap();
    let before = index.reader().searcher();
    assert_eq!(
        before.segment_readers().len(),
        9,
        "commit reload precedes the held merge"
    );
    let reloads = index.reload_count_for_test.load(AtomicOrdering::Relaxed);
    drop(release);
    let metric = |name: &str| {
        gather_write_queue_phase_metric_families()
            .iter()
            .filter(|f| f.get_name() == name)
            .flat_map(|f| f.get_metric())
            .filter(|m| {
                m.get_label()
                    .iter()
                    .any(|l| l.get_name() == "tenant" && l.get_value() == tenant)
            })
            .map(|m| {
                if name == "flapjack_write_queue_writer_closes_total" {
                    m.get_counter().get_value()
                } else {
                    m.get_gauge().get_value()
                }
            })
            .sum::<f64>()
    };
    tokio::time::timeout(Duration::from_secs(45), async {
        while metric("flapjack_write_queue_writer_closes_total") == 0.0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("configured idle close must finish after the real merge");
    let disk = index.inner().searchable_segment_metas().unwrap().len();
    assert!(disk < before.segment_readers().len());
    assert_eq!(metric("flapjack_write_queue_live_segments"), disk as f64);
    assert_eq!(metric("flapjack_write_queue_reader_segments"), 9.0);
    assert_eq!(
        index.reload_count_for_test.load(AtomicOrdering::Relaxed),
        reloads
    );
    assert_eq!(before.num_docs(), 9);
    manager.graceful_shutdown().await;
}
