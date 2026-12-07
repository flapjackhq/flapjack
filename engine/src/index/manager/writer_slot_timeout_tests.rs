//! A batch the worker could not start, because no writer slot came free within
//! the bound or the index settings could not be read, holds no writer state:
//! the worker answers its writes with a retryable 503, forgets them, and takes
//! the next write. A failure after staging still stops the worker until
//! restart. A client batch waits a short bound for its slot, so while every
//! slot stays busy its writes are refused inside the client's patience; other
//! waits keep the full bound. The writer-slot bound is a process-wide env var,
//! so these tests share the key every test that shortens it uses.
use super::*;
use crate::index::memory::WriterGuard;
use crate::index::write_queue::CLIENT_BATCH_SLOT_WAIT;

const ANSWER_WITHIN: Duration = Duration::from_secs(10);

fn hold_every_slot(budget: &MemoryBudget) -> Vec<WriterGuard> {
    let mut held = Vec::new();
    while let Ok(guard) = budget.acquire_writer() {
        held.push(guard);
    }
    held
}

async fn admit_and_wait(manager: &IndexManager, tenant: &str, id: &str) -> (TaskInfo, Result<()>) {
    let task = manager
        .admit_documents_durable(tenant, vec![write_queue_test_document(id, "write")])
        .unwrap_or_else(|error| panic!("write {id} was not admitted: {error:?}"));
    let answer = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, ANSWER_WITHIN)
        .await;
    (task, answer)
}

/// The refused write reads failed, leaves no admission record to replay, and is
/// never applied by the next flush; the worker answers the next write with 200.
async fn assert_worker_carries_on(
    manager: &IndexManager,
    root: &Path,
    tenant: &str,
    refused: &TaskInfo,
) {
    assert_eq!(
        tenant_admission_record_count(root, tenant),
        0,
        "the refused write's admission record would replay it at the next restart"
    );
    let (_, next) = admit_and_wait(manager, tenant, "next").await;
    next.expect("the write after the refused batch must answer 200");
    assert!(manager.get_document(tenant, "next").unwrap().is_some());
    assert!(
        manager.get_document(tenant, "refused").unwrap().is_none(),
        "a write answered as failed was applied by a later flush"
    );
    assert!(
        matches!(
            manager.get_task(&refused.id).unwrap().status,
            TaskStatus::Failed(_)
        ),
        "the refused write must still read failed"
    );
    assert_eq!(tenant_admission_record_count(root, tenant), 0);
}

#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_write_refused_for_want_of_a_writer_slot_leaves_the_worker_running() {
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set("25");
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("slots").unwrap();
    let held = hold_every_slot(&manager.writer_budget);

    let (refused, answer) = admit_and_wait(&manager, "slots", "refused").await;
    let error = answer.expect_err("every slot is held past the bound");
    assert!(
        matches!(error, FlapjackError::TooManyConcurrentWrites { .. }),
        "got {error:?}"
    );
    assert_eq!(error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);

    drop(held);
    assert_worker_carries_on(&manager, root.path(), "slots", &refused).await;

    drop(manager);
    let restarted = IndexManager::new(root.path());
    assert!(restarted.get_document("slots", "next").unwrap().is_some());
    assert!(
        restarted
            .get_document("slots", "refused")
            .unwrap()
            .is_none(),
        "the restart replayed a write answered as failed"
    );
    assert_eq!(tenant_admission_record_count(root.path(), "slots"), 0);
}

fn record_on_disk(root: &Path, tenant: &str, task_id: &str) -> bool {
    std::fs::read_dir(root.join(tenant).join("write_admission"))
        .unwrap()
        .filter_map(|entry| std::fs::read_to_string(entry.unwrap().path()).ok())
        .any(|record| record.contains(task_id))
}

/// A refused write whose admission record cannot be removed is not answered
/// as failed: the worker stops with the removal error and the waiter's
/// stopped-task cleanup decides the write, as for a failed batch.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_refused_write_whose_record_cannot_be_removed_is_not_answered_as_failed() {
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set("300");
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("removal").unwrap();
    let _held = hold_every_slot(&manager.writer_budget);
    let task = manager
        .admit_documents_durable(
            "removal",
            vec![write_queue_test_document("refused", "write")],
        )
        .unwrap();
    // An unreadable record makes every removal in this store fail. The worker
    // is still inside its 300 ms slot wait.
    let admission = root.path().join("removal").join("write_admission");
    std::fs::write(admission.join("zz-unreadable.json"), b"not a record").unwrap();

    let worker = manager.write_task_handles.get("removal").unwrap().clone();
    assert!(worker.drain("removal".to_string()).await.is_err());
    let status = manager.get_task(&task.id).unwrap().status;
    assert!(
        !matches!(status, TaskStatus::Failed(_)),
        "the write reads failed while its record is still on disk: {status:?}"
    );
    assert!(record_on_disk(root.path(), "removal", &task.id));
    let answer = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, Duration::from_millis(25))
        .await;
    assert!(
        answer.is_ok() && record_on_disk(root.path(), "removal", &task.id),
        "a write whose record stays must be acknowledged for replay, got {answer:?}"
    );
}

/// Every slot is held, the free ones by idle queue writers of other indexes,
/// which give a slot up only to a registered waiter: a write to an index
/// without a writer lands, also right after another write was refused.
/// The same refused write whose own record cannot be read has nothing a
/// restart could replay, so its timed-out wait stays the retryable timeout.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_refused_write_whose_own_record_cannot_be_read_stays_a_retryable_timeout() {
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set("300");
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("own_record").unwrap();
    let _held = hold_every_slot(&manager.writer_budget);
    let task = manager
        .admit_documents_durable(
            "own_record",
            vec![write_queue_test_document("refused", "write")],
        )
        .unwrap();
    let admission = root.path().join("own_record").join("write_admission");
    let own = std::fs::read_dir(&admission)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| std::fs::read_to_string(path).is_ok_and(|r| r.contains(&task.id)))
        .expect("the write's admission record");
    std::fs::write(&own, b"not a record").unwrap();

    let worker = manager
        .write_task_handles
        .get("own_record")
        .unwrap()
        .clone();
    assert!(worker.drain("own_record".to_string()).await.is_err());
    let answer = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, Duration::from_millis(25))
        .await;
    assert!(
        matches!(answer, Err(FlapjackError::WriteAckTimeout)),
        "an unreadable own record cannot be replayed, got {answer:?}"
    );
}

#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_write_lands_when_idle_writers_hold_every_slot() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("fresh").unwrap();
    let short = WriteQueueWriterAcquireTimeoutEnvGuard::set("25");
    let busy = hold_every_slot(&manager.writer_budget);
    let (_, refused) = admit_and_wait(&manager, "fresh", "refused").await;
    refused.expect_err("every slot is held by a busy holder");
    drop(busy);
    drop(short);

    // Two idle queue writers hold slots and busy holders the rest, as on a
    // server where some indexes were written in the last 30 s: only an idle
    // writer giving way to a registered waiter lets the next write land.
    for name in ["idle-0", "idle-1"] {
        manager.create_tenant(name).unwrap();
        let doc = write_queue_test_document("doc", "idle holder");
        manager.add_documents_sync(name, vec![doc]).await.unwrap();
    }
    let held = hold_every_slot(&manager.writer_budget);
    assert_eq!(
        held.len() + 2,
        manager.writer_budget.max_concurrent_writers()
    );

    let (_, landed) = admit_and_wait(&manager, "fresh", "landed").await;
    landed.expect("an idle holder gives its slot to the waiting write");
    assert!(manager.get_document("fresh", "landed").unwrap().is_some());
}

async fn wait_timed(
    manager: &IndexManager,
    task: &TaskInfo,
    sent: Instant,
) -> (Result<()>, Duration) {
    let answer = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, ANSWER_WITHIN)
        .await;
    (answer, sent.elapsed())
}

/// Every slot held by busy holders: a write is refused (503, Retry-After 1 s)
/// after one client wait plus its batch window, and a second write sent
/// during the first one's wait after at most two waits. The worker carries
/// on, and once a slot frees the next write lands.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn writes_are_refused_after_one_client_wait_while_every_slot_stays_busy() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("busy").unwrap();
    let held = hold_every_slot(&manager.writer_budget);

    let first_sent = Instant::now();
    let doc = write_queue_test_document("first", "write");
    let first = manager.admit_documents_durable("busy", vec![doc]).unwrap();
    tokio::time::sleep(CLIENT_BATCH_SLOT_WAIT / 5).await;
    let second_sent = Instant::now();
    let doc = write_queue_test_document("second", "write");
    let second = manager.admit_documents_durable("busy", vec![doc]).unwrap();
    let (first_answer, second_answer) = tokio::join!(
        wait_timed(&manager, &first, first_sent),
        wait_timed(&manager, &second, second_sent)
    );
    for ((answer, took), limit) in [
        (first_answer, CLIENT_BATCH_SLOT_WAIT * 2),
        (second_answer, CLIENT_BATCH_SLOT_WAIT * 3),
    ] {
        let error = answer.expect_err("every slot stays busy");
        assert!(
            matches!(error, FlapjackError::TooManyConcurrentWrites { .. }),
            "got {error:?}"
        );
        assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));
        assert!(
            took < limit,
            "a write was answered {took:?} after it was sent"
        );
    }

    drop(held);
    let (_, next) = admit_and_wait(&manager, "busy", "next").await;
    next.expect("a freed slot takes the next write");
    assert!(manager.get_document("busy", "next").unwrap().is_some());
    for refused in ["first", "second"] {
        assert!(manager.get_document("busy", refused).unwrap().is_none());
    }
}

/// A compaction and a facet rebuild keep the full slot bound (four client
/// bounds here): sent while every slot is busy, each is still waiting at twice the
/// client bound, finishes once a slot frees, and the worker carries on.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn compaction_and_facet_rebuild_wait_their_own_bound() {
    // A full bound well past the sleep below, short enough for the test.
    let full = (CLIENT_BATCH_SLOT_WAIT * 4).as_millis().to_string();
    let _bound = WriteQueueWriterAcquireTimeoutEnvGuard::set(&full);
    for tenant in ["compact", "rebuild"] {
        // A fresh manager each time: the first worker's idle writer would give
        // its slot to the second index's waiting write.
        let root = TempDir::new().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant(tenant).unwrap();
        let held = hold_every_slot(&manager.writer_budget);
        let (_, refused) = admit_and_wait(&manager, tenant, "refused").await;
        refused.expect_err("every slot is busy");
        let task = if tenant == "compact" {
            manager.compact_index(tenant)
        } else {
            manager.rebuild_facets(tenant, crate::index::settings::IndexSettings::default())
        }
        .unwrap();
        tokio::time::sleep(CLIENT_BATCH_SLOT_WAIT * 2).await;
        let status = manager.get_task(&task.id).unwrap().status;
        assert!(
            matches!(status, TaskStatus::Enqueued | TaskStatus::Processing),
            "the {tenant} task gave up before its own bound: {status:?}"
        );

        drop(held);
        manager
            .wait_for_write_durable_with_timeout_for_test(&task.id, ANSWER_WITHIN)
            .await
            .unwrap_or_else(|error| panic!("the {tenant} task failed: {error:?}"));
        let (_, next) = admit_and_wait(&manager, tenant, "next").await;
        next.expect("the worker carries on");
    }
}

#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_write_refused_for_unreadable_settings_leaves_the_worker_running() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("settings").unwrap();
    let settings_path = root.path().join("settings").join("settings.json");
    let original = std::fs::read(&settings_path).ok();
    std::fs::write(&settings_path, b"{ not json").unwrap();

    let (refused, answer) = admit_and_wait(&manager, "settings", "refused").await;
    let error = answer.expect_err("the worker cannot read the settings");
    assert_eq!(
        error.status_code(),
        http::StatusCode::SERVICE_UNAVAILABLE,
        "unreadable settings must answer a retryable 503, got {error:?}"
    );
    assert!(error.retry_after().is_some(), "got {error:?}");

    match original {
        Some(bytes) => std::fs::write(&settings_path, bytes).unwrap(),
        None => std::fs::remove_file(&settings_path).unwrap(),
    }
    assert_worker_carries_on(&manager, root.path(), "settings", &refused).await;
}

/// Guard: a failure after the batch was staged still stops the worker, and the
/// index refuses writes with 429 until restart, as before.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_failed_commit_still_stops_the_worker() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("commit").unwrap();
    let _fault = crate::index::write_queue::fail_next_finalization_for_test(
        "commit",
        crate::index::write_queue::FinalizationFaultPoint::BeforeTantivyCommit,
    );

    let (_, answer) = admit_and_wait(&manager, "commit", "failed").await;
    answer.expect_err("the commit was made to fail");
    let worker = manager
        .write_task_handles
        .get("commit")
        .expect("the stopped worker's handle stays registered")
        .clone();
    assert!(worker.drain("commit".to_string()).await.is_err());
    let next =
        manager.admit_documents_durable("commit", vec![write_queue_test_document("next", "write")]);
    assert!(
        matches!(next, Err(FlapjackError::QueueFull)),
        "got {next:?}"
    );
}

/// A shutdown drains with the full slot bound: a write accepted before it is
/// still waiting at twice the client bound while every slot is busy, and is
/// committed once a slot frees instead of being refused.
#[tokio::test]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn a_shutdown_drain_keeps_the_full_slot_bound() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("drain").unwrap();
    let held = hold_every_slot(&manager.writer_budget);
    let doc = write_queue_test_document("accepted", "write");
    let task = manager.admit_documents_durable("drain", vec![doc]).unwrap();
    let shutdown = tokio::spawn({
        let manager = Arc::clone(&manager);
        async move { manager.graceful_shutdown().await }
    });

    tokio::time::sleep(CLIENT_BATCH_SLOT_WAIT * 2).await;
    let status = manager.get_task(&task.id).unwrap().status;
    assert!(
        matches!(status, TaskStatus::Enqueued | TaskStatus::Processing),
        "the drain gave up after the client bound: {status:?}"
    );
    drop(held);
    shutdown.await.unwrap();
    assert!(matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Succeeded
    ));
    assert!(manager.get_document("drain", "accepted").unwrap().is_some());
}
