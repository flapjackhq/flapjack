//! Native replay and fresh-End ordering, not a simulated read-side cache.
use super::*;
use crate::types::Document;
use tokio::sync::Notify;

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
            log.read_miss_frontier("docs", HaLog::read_miss_deadline())
                .await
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
    if let Ok(Some(proof)) = result {
        proof.check(&log).unwrap();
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
    .expect("the later request must drive its own fresh probe, not wait for the 60s poll");
    follower.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn read_frontier_timeout_does_not_cancel_owned_native_apply() {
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
    gate.release();
    assert!(entered, "fixture must block the actual native commit");
    assert!(refused, "HTTP wait must expire independently of APPLY");
    tokio::time::timeout(Duration::from_secs(5), async {
        while follower
            .get_document("docs", "held-native-apply")
            .unwrap()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed-out waiter cancelled follower APPLY");
    // The next cohort gets a fresh probe immediately. The timed-out cohort's
    // End is never reused, and native APPLY still belongs to the follower.
    let proof = log
        .read_miss_frontier("docs", HaLog::read_miss_deadline())
        .await
        .unwrap()
        .unwrap();
    proof.check(&log).unwrap();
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
