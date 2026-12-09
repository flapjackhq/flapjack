//! A clear takes its writer slot the way a queue writer does: idle holders are
//! asked to yield, busy holders are waited for up to the writer-acquire bound,
//! and only then is the clear refused with the queue's typed error. Its waits
//! (slot and epoch file lock) run on the blocking pool, and it empties the
//! index's cache only once it has its slot. The bound is a process-wide env
//! var, so these tests share the key every test that shortens it uses.
use super::*;
use crate::index::memory::WriterGuard;

fn manager_with_target(root: &TempDir) -> (Arc<IndexManager>, Arc<MemoryBudget>) {
    let manager = IndexManager::new(root.path());
    manager.create_tenant("target").unwrap();
    let budget = Arc::clone(&manager.writer_budget);
    (manager, budget)
}

/// Give the target one record without leaving a queue writer holding a slot:
/// the record arrives as an oplog tail that a cold load replays.
fn seed_target_record(manager: &IndexManager) {
    let oplog = manager.get_or_create_oplog_result("target").unwrap();
    let body = serde_json::json!({"objectID": "old", "title": "old record"});
    let row = serde_json::json!({"objectID": "old", "body": body});
    oplog.append_batch(&[("upsert".to_string(), row)]).unwrap();
    drop(oplog);
    manager.unload(&"target".to_string()).unwrap();
    manager.get_or_load("target").unwrap();
    assert_eq!(manager.tenant_doc_count("target"), Some(1));
}

/// Every slot is held, and the only holders that can give one up are queue
/// writers that finished their write and are idle, as on a server where many
/// indexes were written in the last 30 s. Two idle writers keep the setup far
/// inside their 30 s idle timeout; busy guards hold the other slots.
async fn hold_every_slot_with_idle_queue_writers(
    manager: &IndexManager,
    budget: &MemoryBudget,
) -> Vec<WriterGuard> {
    for name in ["idle-0", "idle-1"] {
        manager.create_tenant(name).unwrap();
        let doc = write_queue_test_document("doc", "idle holder");
        manager.add_documents_sync(name, vec![doc]).await.unwrap();
    }
    assert_eq!(budget.active_writers(), 2, "both idle writers hold a slot");
    let busy = hold_every_slot(budget);
    assert_eq!(busy.len() + 2, budget.max_concurrent_writers());
    busy
}

fn hold_every_slot(budget: &MemoryBudget) -> Vec<WriterGuard> {
    let mut held = Vec::new();
    while let Ok(guard) = budget.acquire_writer() {
        held.push(guard);
    }
    held
}

async fn wait_until_a_clear_waits_for_a_slot(budget: &MemoryBudget) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !budget.has_writer_waiters() {
        assert!(Instant::now() < deadline, "clear never asked for a slot");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn spawn_clear(manager: &Arc<IndexManager>) -> tokio::task::JoinHandle<Result<()>> {
    let manager = Arc::clone(manager);
    tokio::spawn(async move { manager.clear_index_documents("target").await })
}

#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn clear_takes_a_slot_from_idle_queue_writers() {
    let root = TempDir::new().unwrap();
    let (manager, budget) = manager_with_target(&root);
    seed_target_record(&manager);
    let _busy = hold_every_slot_with_idle_queue_writers(&manager, &budget).await;

    manager.clear_index_documents("target").await.unwrap();
    assert_eq!(manager.tenant_doc_count("target"), Some(0));
}

/// While the clear waits, searches keep the cached reader (no reopen from
/// disk per search) and still see the records; the clear then completes.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn clear_waits_for_a_busy_slot_and_searches_keep_the_cached_reader() {
    let root = TempDir::new().unwrap();
    let (manager, budget) = manager_with_target(&root);
    seed_target_record(&manager);
    let cached = manager.get_or_load("target").unwrap();
    let mut held = hold_every_slot(&budget);
    let clear = spawn_clear(&manager);

    wait_until_a_clear_waits_for_a_slot(&budget).await;
    assert!(
        !clear.is_finished(),
        "clear must wait for a slot, not answer"
    );
    let served = manager.get_or_load("target").unwrap();
    assert!(
        Arc::ptr_eq(&cached, &served),
        "a search during the wait must use the cached index, not reopen it"
    );
    assert_eq!(
        manager.search("target", "", None, None, 10).unwrap().total,
        1
    );

    held.pop();
    clear.await.unwrap().unwrap();
    assert_eq!(manager.tenant_doc_count("target"), Some(0));
}

/// A second clear of the same index waits for the first one's epoch fence.
/// That wait must not hold the only runtime thread: a search on another index
/// still answers while both clears wait. A clear that blocks that thread also
/// stops the runtime's own timers, so the test bounds the whole runtime from
/// another thread and fails by assertion instead of hanging.
#[test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
fn overlapping_clears_leave_the_runtime_free_for_other_searches() {
    let (done, finished) = std::sync::mpsc::channel();
    let runtime = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(overlapping_clears_with_a_search_on_another_index());
        done.send(()).unwrap();
    });
    match finished.recv_timeout(Duration::from_secs(30)) {
        Ok(()) => runtime.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(runtime.join().unwrap_err())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("overlapping clears blocked the only runtime thread for 30 s")
        }
    }
}

async fn overlapping_clears_with_a_search_on_another_index() {
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set("5000");
    let root = TempDir::new().unwrap();
    let (manager, budget) = manager_with_target(&root);
    seed_target_record(&manager);
    manager.create_tenant("other").unwrap();
    let mut held = hold_every_slot(&budget);
    let first = spawn_clear(&manager);
    wait_until_a_clear_waits_for_a_slot(&budget).await;

    let started = Instant::now();
    let second = spawn_clear(&manager);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        manager.search("other", "", None, None, 10).unwrap().total,
        0
    );
    let answered = started.elapsed();
    assert!(
        answered < Duration::from_secs(10),
        "a search on another index waited {answered:?} behind the overlapping clears"
    );
    assert!(!first.is_finished() && !second.is_finished());

    held.truncate(held.len() - 2);
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(manager.tenant_doc_count("target"), Some(0));
}

/// A holder that never gives its slot up: the clear answers with the same 503
/// refusal a queue write gets, and only once the bound has passed.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn clear_is_refused_only_after_the_bound_like_a_queue_write() {
    const BOUND: Duration = Duration::from_millis(200);
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set("200");
    let root = TempDir::new().unwrap();
    let (manager, budget) = manager_with_target(&root);
    manager.create_tenant("queued").unwrap();
    let _held = hold_every_slot(&budget);

    let started = Instant::now();
    let cleared = manager.clear_index_documents("target").await;
    let waited = started.elapsed();
    let doc = write_queue_test_document("doc", "queued write");
    let queued = manager.add_documents_sync("queued", vec![doc]).await;

    assert!(
        waited >= BOUND,
        "clear answered after {waited:?}, before the bound"
    );
    match (&cleared, &queued) {
        (
            Err(clear @ FlapjackError::TooManyConcurrentWrites { max: clear_max, .. }),
            Err(queue @ FlapjackError::TooManyConcurrentWrites { max: queue_max, .. }),
        ) => {
            assert_eq!(clear_max, queue_max);
            assert_eq!(clear.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(clear.status_code(), queue.status_code());
        }
        _ => panic!("expected the same typed refusal; clear {cleared:?}, queue {queued:?}"),
    }
}

/// A cold index whose durable tail was never replayed, with every slot held:
/// the clear's replay of that tail runs on the slot the clear waited for, not
/// on a second one, so the clear succeeds, gives its slot back, and the tail's
/// records do not come back when the index is reopened.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn clear_replays_a_cold_tail_on_its_own_slot_when_the_budget_is_full() {
    let root = TempDir::new().unwrap();
    let (manager, budget) = manager_with_target(&root);
    manager.unload(&"target".to_string()).unwrap();
    let oplog = manager.get_or_create_oplog_result("target").unwrap();
    let body = serde_json::json!({"objectID": "old", "title": "old record"});
    let row = serde_json::json!({"objectID": "old", "body": body});
    oplog.append_batch(&[("upsert".to_string(), row)]).unwrap();
    drop(oplog);
    assert_eq!(
        crate::index::oplog::read_committed_seq(&root.path().join("target")),
        0
    );
    // One idle queue writer, so exactly one holder yields its slot to the
    // clear and the count after the clear is known exactly.
    manager.create_tenant("idle").unwrap();
    let doc = write_queue_test_document("doc", "idle holder");
    manager.add_documents_sync("idle", vec![doc]).await.unwrap();
    let busy = hold_every_slot(&budget);
    assert_eq!(busy.len() + 1, budget.max_concurrent_writers());

    manager.clear_index_documents("target").await.unwrap();
    assert_eq!(
        budget.active_writers(),
        busy.len(),
        "the idle holder yielded and the clear gave back the slot it took"
    );
    manager.unload(&"target".to_string()).unwrap();
    manager.get_or_load("target").unwrap();
    assert_eq!(manager.tenant_doc_count("target"), Some(0));
    assert_eq!(
        manager
            .search("target", "old", None, None, 10)
            .unwrap()
            .total,
        0
    );
}

/// A cold index whose tree will not open (here a damaged meta.json) is not
/// taken by the clear's cold-index shortcut: it goes through create and the
/// normal load, as before the shortcut existed, and the clear answers what
/// that load answers. (The load's rebuild-from-oplog fallback cannot create
/// over an existing meta.json, so here that answer is an error, as before.)
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn clear_of_a_cold_index_whose_tree_will_not_open_answers_as_the_load_does() {
    let root = TempDir::new().unwrap();
    let (manager, _budget) = manager_with_target(&root);
    seed_target_record(&manager);
    manager.unload(&"target".to_string()).unwrap();
    std::fs::write(root.path().join("target").join("meta.json"), b"not json").unwrap();

    let cleared = manager.clear_index_documents("target").await;
    let loaded = manager.get_or_load("target").map(|_| ());
    assert_eq!(format!("{cleared:?}"), format!("{loaded:?}"));
}

/// Ordinary clears fence and drain the queue; they cannot share its uncommitted
/// writer batch. Hold a real save immediately before commit to prove the drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_clear_waits_for_buffered_save_and_leaves_no_records() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "live-clear-buffered-save";
    manager.create_tenant(name).unwrap();
    let (entered, observed) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = std::sync::Mutex::new(released);
    let hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        name,
        Arc::new(move |_| {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let task = manager
        .admit_documents_durable(
            name,
            vec![write_queue_test_document("saved", "buffered before clear")],
        )
        .unwrap();
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(10)).unwrap())
        .await
        .unwrap();
    let clearing = manager.clone();
    let clear = tokio::spawn(async move { clearing.clear_index_documents(name).await });
    let target = publication::PublicationTarget::new(name).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !publication::publication_admission_is_fenced(root.path(), &target) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !clear.is_finished(),
        "clear must wait for the admitted buffered save"
    );
    release.send(()).unwrap();
    drop(hook);
    manager.wait_for_write_durable(&task.id).await.unwrap();
    clear.await.unwrap().unwrap();
    assert_eq!(manager.tenant_doc_count(name), Some(0));
    assert!(manager.get_document(name, "saved").unwrap().is_none());
    manager.graceful_shutdown().await;
}
