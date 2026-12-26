//! Native replay and fresh-End ordering, not a simulated read-side cache.
use super::*;
use crate::types::Document;
use tokio::sync::Notify;

// Retry only availability refusals; every attempt creates its own unchanged
// product deadline. Unexpected errors and successful-but-wrong replies stop here.
async fn expect_frontier<T, F, Fut>(mut request: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match request().await {
                Err(FlapjackError::IndexPaused(_)) => tokio::task::yield_now().await,
                result => return result.unwrap(),
            }
        }
    })
    .await
    .expect("fresh read frontier unavailable after 5s")
}

// Deadline identity is retained by the proof even though its cohort is private.
// Reject older replies before turning scheduling-only expiry into a refusal.
fn check_request_proof(
    proof: &ReadFrontierProof,
    log: &HaLog,
    deadline: tokio::time::Instant,
) -> Result<()> {
    assert_eq!(
        proof.deadline_for_test(),
        deadline,
        "proof belongs to an older request"
    );
    let result = proof.check(log);
    if matches!(result, Err(FlapjackError::IndexPaused(_))) {
        proof.check_current(log).unwrap();
        assert!(tokio::time::Instant::now() >= deadline);
    }
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[should_panic(expected = "proof belongs to an older request")]
async fn read_frontier_old_proof_fails_without_retry() {
    let _credentials = tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_store, _writer, log) = tests::capture_writer_fixture(root.path()).await;
    let old_deadline = tokio::time::Instant::now() - Duration::from_millis(1);
    let mut old_proof = log.task_history_read_proof("docs", old_deadline);
    expect_frontier(|| {
        let deadline = HaLog::read_miss_deadline();
        let proof = old_proof.take().expect("an old proof was retried");
        std::future::ready(check_request_proof(&proof, &log, deadline))
    })
    .await;
}

async fn follower(source: &HaLog, root: &Path) -> Arc<IndexManager> {
    let manager = IndexManager::new(root);
    manager.create_tenant("docs").unwrap();
    let mut config = source.config.clone();
    config.poll_interval = Duration::from_secs(60);
    manager.enable_ha_log(config).await.unwrap();
    manager
}

async fn write(manager: &IndexManager, id: &str) {
    let task = manager
        .add_documents_durable(
            "docs",
            vec![
                Document::from_json(&serde_json::json!({"objectID":id,"marker":"acknowledged"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    manager
        .ha_log()
        .unwrap()
        .confirm_task(manager, &task.id)
        .await
        .unwrap();
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
    assert!(manager.get_document("docs", id).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn read_frontier_end_before_request_cannot_certify_a_later_miss() {
    let _credentials = tests::Credentials::local();
    let source_root = tempfile::tempdir().unwrap();
    let (_store, writer, source) = tests::capture_writer_fixture(source_root.path()).await;
    let root = tempfile::tempdir().unwrap();
    let follower = follower(&source, root.path()).await;
    let log = Arc::clone(follower.ha_log().unwrap());
    let upload = log.index_upload("docs").unwrap();
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *upload.read_frontier.after_fresh_end.lock().unwrap() =
        Some((arrived.clone(), release.clone()));
    // An earlier caller can time out while its owned follower probe continues.
    upload.read_frontier.request().unwrap();
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    write(&writer, "after-old-end").await;
    assert!(follower
        .get_document("docs", "after-old-end")
        .unwrap()
        .is_none());
    let reader = {
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            let deadline = HaLog::read_miss_deadline();
            let proof = log.read_miss_frontier("docs", deadline).await?;
            if let Some(proof) = &proof {
                check_request_proof(proof, &log, deadline)?;
            }
            Ok::<_, FlapjackError>(proof)
        })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while upload.read_frontier.requested.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.notify_one();
    let result = reader.await.unwrap();
    // A bounded refusal is safe under a busy host. A successful proof MUST
    // cover the append after the old probe, never reuse that older End.
    if let Ok(Some(_)) = result {
        assert!(
            follower
                .get_document("docs", "after-old-end")
                .unwrap()
                .is_some(),
            "a pre-request End certified stale absence"
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while follower
            .get_document("docs", "after-old-end")
            .unwrap()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a pre-request End certified stale absence: no fresh probe before the 60s poll");
    follower.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn read_frontier_timeout_does_not_cancel_owned_native_apply() {
    timeout_does_not_cancel_apply(false).await;
}

// Negative control: cancel publication at the native commit after the waiter
// expires. Retrying proofs must not rescue the earlier APPLY assertion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[should_panic(expected = "timed-out waiter cancelled follower APPLY")]
async fn read_frontier_detects_cancelled_apply() {
    timeout_does_not_cancel_apply(true).await;
}

async fn timeout_does_not_cancel_apply(cancel_apply: bool) {
    let _credentials = tests::Credentials::local();
    let source_root = tempfile::tempdir().unwrap();
    let (_store, writer, source) = tests::capture_writer_fixture(source_root.path()).await;
    let root = tempfile::tempdir().unwrap();
    let follower = follower(&source, root.path()).await;
    write(&writer, "held-native-apply").await;
    let log = Arc::clone(follower.ha_log().unwrap());
    let mut gate = native_phase_test_gate::NativePhaseGate::new("docs", || {});
    let _hook =
        crate::index::write_queue::set_before_tantivy_commit_hook_for_test("docs", gate.hook());
    let reader = {
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            log.read_miss_frontier("docs", HaLog::read_miss_deadline())
                .await
        })
    };
    let entered = gate.reached().await;
    let refused = matches!(reader.await.unwrap(), Err(FlapjackError::IndexPaused(_)));
    let cancel = cancel_apply.then(|| crate::index::write_queue::fail_next_commit_for_test("docs"));
    gate.release();
    assert!(entered, "fixture must block the actual native commit");
    assert!(refused, "HTTP wait must expire independently of APPLY");
    let publication = tokio::time::timeout(Duration::from_secs(5), async {
        while follower
            .get_document("docs", "held-native-apply")?
            .is_none()
        {
            tokio::task::yield_now().await;
        }
        Ok::<_, FlapjackError>(())
    })
    .await;
    if let Some(cancel) = &cancel {
        assert!(cancel.was_triggered(), "native commit fault did not fire");
    }
    publication
        .expect("timed-out waiter cancelled follower APPLY")
        .expect("timed-out waiter cancelled follower APPLY: publication unreadable");
    // The next cohort gets a fresh probe immediately. The timed-out cohort's
    // End is never reused, and native APPLY still belongs to the follower.
    let proof = expect_frontier(|| async {
        let deadline = HaLog::read_miss_deadline();
        let proof = log
            .read_miss_frontier("docs", deadline)
            .await?
            .expect("follower must return an absence proof");
        check_request_proof(&proof, &log, deadline)?;
        Ok(proof)
    })
    .await;
    // A later local registration removal must invalidate even a proved miss.
    log.indexes.write().unwrap().remove("docs");
    assert!(matches!(
        proof.check(&log),
        Err(FlapjackError::IndexPaused(_))
    ));
    follower.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn read_frontier_pending_task_does_not_authorize_absence_during_native_apply() {
    let _credentials = tests::Credentials::local();
    let source_root = tempfile::tempdir().unwrap();
    let (_store, writer, source) = tests::capture_writer_fixture(source_root.path()).await;
    let root = tempfile::tempdir().unwrap();
    let follower = follower(&source, root.path()).await;
    write(&writer, "task-awaits-native-apply").await;
    let log = Arc::clone(follower.ha_log().unwrap());
    let mut gate = native_phase_test_gate::NativePhaseGate::new("docs", || {});
    let _hook =
        crate::index::write_queue::set_before_tantivy_commit_hook_for_test("docs", gate.hook());
    let pending = {
        let log = log.clone();
        tokio::spawn(async move {
            log.read_task_frontier("docs", HaLog::read_miss_deadline())
                .await
        })
    };
    let entered = gate.reached().await;
    let task_reply = pending.await.unwrap();
    let later_task_reply = log
        .read_task_frontier("docs", HaLog::read_miss_deadline())
        .await;
    // An independent object miss cannot turn that progress into a404. Its
    // native commit remains blocked past the unchanged100ms proof deadline.
    let object_reply = log
        .read_miss_frontier("docs", HaLog::read_miss_deadline())
        .await;
    let still_absent = follower
        .get_document("docs", "task-awaits-native-apply")
        .unwrap()
        .is_none();
    let applied_in_budget = log
        .wait_task_apply("docs", HaLog::read_miss_deadline())
        .await;
    gate.release();
    tokio::time::timeout(Duration::from_secs(5), async {
        while follower
            .get_document("docs", "task-awaits-native-apply")
            .unwrap()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    follower.graceful_shutdown().await;
    writer.graceful_shutdown().await;
    assert!(entered, "fixture must hold the actual native commit");
    assert!(
        matches!(task_reply, Ok(TaskReadFrontier::Pending)),
        "safe pending task waited for an absence proof"
    );
    assert!(
        matches!(later_task_reply, Ok(TaskReadFrontier::Pending)),
        "a later task poll waited for the already-running native APPLY"
    );
    assert!(still_absent);
    assert!(
        !applied_in_budget,
        "pending APPLY wait escaped its original budget"
    );
    assert!(
        matches!(object_reply, Err(FlapjackError::IndexPaused(_))),
        "pending task progress certified object absence"
    );
}
