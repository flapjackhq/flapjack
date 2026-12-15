//! HA capacity waits own no publication fence or durable request record.
use super::*;
use crate::index::manager::publication::{self, PublicationTarget};
use crate::index::write_queue::{WriteOp, WriteQueue};

struct QueueRestore {
    manager: Arc<IndexManager>,
    original: WriteQueue,
}

impl Drop for QueueRestore {
    fn drop(&mut self) {
        if let Some(mut queue) = self.manager.write_queues.get_mut("docs") {
            queue.sender = self.original.clone();
        }
    }
}

fn full_queue(manager: &Arc<IndexManager>) -> (QueueRestore, tokio::sync::mpsc::Receiver<WriteOp>) {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    sender
        .try_send(WriteOp {
            task_id: "capacity-only-not-admitted".into(),
            actions: Vec::new(),
        })
        .unwrap();
    let original = {
        let mut queue = manager.write_queues.get_mut("docs").unwrap();
        std::mem::replace(&mut queue.sender, sender)
    };
    (
        QueueRestore {
            manager: Arc::clone(manager),
            original,
        },
        receiver,
    )
}

fn waiting_document() -> Document {
    Document::from_json(&serde_json::json!({"objectID":"after-capacity","marker":"one"})).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review_single_stage_keeps_immediate_capacity_refusal() {
    let _credentials = super::super::tests::Credentials::local();
    let previous = std::env::var_os("FLAPJACK_HA_PIPELINE");
    std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    match previous {
        Some(value) => std::env::set_var("FLAPJACK_HA_PIPELINE", value),
        None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
    }
    let (restore, _receiver) = full_queue(&manager);
    let mut operation = Box::pin(manager.admit_ha_document_actions(
        "docs",
        vec![crate::index::write_queue::WriteAction::Upsert(
            waiting_document(),
        )],
    ));
    let result = futures::poll!(operation.as_mut());
    assert!(
        matches!(
            result,
            std::task::Poll::Ready(Err(FlapjackError::QueueFull))
        ),
        "single-stage changed main's refusal: {result:?}"
    );
    drop(operation);
    drop(restore);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review_caps_waiters_and_cancellation_releases_budget() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let (restore, _receiver) = full_queue(&manager);
    let mut waiters = Vec::new();
    for _ in 0..4 {
        let mut operation = Box::pin(manager.admit_ha_document_actions("docs", Vec::new()));
        assert!(futures::poll!(operation.as_mut()).is_pending());
        waiters.push(operation);
    }
    let mut overflow = Box::pin(manager.admit_ha_document_actions("docs", Vec::new()));
    let result = futures::poll!(overflow.as_mut());
    assert!(
        matches!(
            result,
            std::task::Poll::Ready(Err(FlapjackError::QueueFull))
        ),
        "uncapped waiter retained another request body: {result:?}"
    );
    drop(overflow);
    waiters.pop();
    let mut replacement = Box::pin(manager.admit_ha_document_actions("docs", Vec::new()));
    assert!(futures::poll!(replacement.as_mut()).is_pending());
    drop(replacement);
    drop(waiters);
    drop(restore);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review_background_metadata_capacity_has_a_deadline() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let (restore, _receiver) = full_queue(&manager);
    let result = tokio::time::timeout(
        Duration::from_secs(6),
        manager.enqueue_ha_metadata("docs", "settings", serde_json::json!({}), None),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(FlapjackError::WriteNotApplied))),
        "background capacity refusal must finish before its admission budget without claiming an unknown outcome: {result:?}"
    );
    drop(restore);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review_rechecks_waiting_epoch_generation_cache_and_hold() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    for change in ["epoch", "generation", "cache", "hold"] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) =
            super::super::tests::capture_writer_fixture(root.path()).await;
        let (restore, mut receiver) = full_queue(&manager);
        let before = manager.tenant_tasks_snapshot_for_test("docs").len();
        let mut operation = Box::pin(manager.admit_ha_document_actions(
            "docs",
            vec![crate::index::write_queue::WriteAction::Upsert(
                waiting_document(),
            )],
        ));
        assert!(futures::poll!(operation.as_mut()).is_pending());
        match change {
            "epoch" => {
                let target = PublicationTarget::new("docs").unwrap();
                let observed = publication::read_publication_epoch(root.path(), &target).unwrap();
                drop(
                    publication::compare_and_advance_publication_epoch(
                        root.path(),
                        &target,
                        observed,
                    )
                    .unwrap(),
                );
            }
            "generation" => {
                log.indexes.write().unwrap().remove("docs");
            }
            "cache" => {
                manager.loaded.remove("docs");
            }
            "hold" => log
                .index_context("docs")
                .unwrap()
                .fail_pipeline("review wait invalidation"),
            _ => unreachable!(),
        }
        receiver.recv().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), operation)
            .await
            .unwrap();
        assert!(
            result.is_err(),
            "{change}: stale waiter admitted: {result:?}"
        );
        assert_eq!(
            manager.tenant_tasks_snapshot_for_test("docs").len(),
            before,
            "{change} allocated a task"
        );
        assert!(receiver.try_recv().is_err(), "{change} sent a write");
        drop(restore);
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_capacity_wait_allocates_nothing_and_holds_no_publication_guard() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let (restore, mut receiver) = full_queue(&manager);
    let before = manager.tenant_tasks_snapshot_for_test("docs").len();
    let mut waiting = Box::pin(manager.add_documents_durable("docs", vec![waiting_document()]));
    let first_poll = futures::poll!(waiting.as_mut());
    assert!(
        first_poll.is_pending(),
        "HA capacity must await a slot, got {first_poll:?}"
    );
    assert_eq!(manager.tenant_tasks_snapshot_for_test("docs").len(), before);
    let target = PublicationTarget::new("docs").unwrap();
    let fence = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(fence) =
                publication::try_fence_publication_admission(root.path(), &target).unwrap()
            {
                break fence;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("a capacity waiter held the publication guard");
    drop(fence);
    receiver.recv().await.unwrap();
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let queued = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued.actions.len(), 1);
    let original = restore.original.clone();
    drop(restore);
    original.send(queued).await.unwrap();
    drop(original);
    let done = waiting.await.unwrap();
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
    assert_eq!(
        manager.get_task(&done.id).unwrap().status,
        TaskStatus::Succeeded
    );
    assert!(_log
        .task_published(&manager.get_task(&done.id).unwrap())
        .unwrap());
    assert!(
        matches!(manager.get_document("docs", "after-capacity").unwrap().unwrap().fields.get("marker"),
                    Some(crate::types::FieldValue::Text(value)) if value == "one")
    );
    tokio::time::timeout(Duration::from_secs(10), manager.graceful_shutdown())
        .await
        .expect("owned queue did not drain after test senders were dropped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_cancelled_capacity_wait_never_admits_later() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let variants: Vec<(
        &str,
        futures::future::BoxFuture<'_, crate::error::Result<()>>,
    )> = vec![(
        "durable save",
        Box::pin(async {
            manager
                .add_documents_durable("docs", vec![waiting_document()])
                .await
                .map(|_| ())
        }),
    )];
    for (kind, mut waiting) in variants {
        let (restore, mut receiver) = full_queue(&manager);
        let before = manager.tenant_tasks_snapshot_for_test("docs").len();
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let sequence = oplog.current_seq();
        let first_poll = futures::poll!(waiting.as_mut());
        assert!(
            first_poll.is_pending(),
            "{kind}: HA capacity must await a slot, got {first_poll:?}"
        );
        drop(waiting);
        receiver.recv().await.unwrap();
        assert!(
            matches!(
                receiver.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "{kind} admitted after cancellation"
        );
        assert_eq!(
            manager.tenant_tasks_snapshot_for_test("docs").len(),
            before,
            "{kind} allocated a task before capacity"
        );
        assert_eq!(
            oplog.current_seq(),
            sequence,
            "{kind} allocated a row before capacity"
        );
        drop(restore);
    }
    tokio::time::timeout(Duration::from_secs(10), manager.graceful_shutdown())
        .await
        .expect("owned queue did not drain after test senders were dropped");
}

async fn accepted_metadata_capacity(kind: &str, expire: bool) {
    use std::future::Future;
    use std::pin::Pin;
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let client = manager
        .enqueue_ha_settings_operation("docs", |_| async { Ok(()) })
        .unwrap();
    let generation = log.index_context("docs").unwrap().generation();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    let (restore, mut receiver) = full_queue(&manager);
    let mut waiters = Vec::new();
    for _ in 0..4 {
        let mut waiting = Box::pin(manager.admit_ha_document_actions("docs", Vec::new()));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        waiters.push(waiting);
    }
    let mut operation: Pin<Box<dyn Future<Output = Result<crate::types::TaskInfo>> + '_>> = if kind
        == "settings"
    {
        Box::pin(manager.enqueue_ha_settings_metadata("docs", serde_json::json!({}), &client.id))
    } else {
        Box::pin(manager.enqueue_ha_accepted_metadata(
            "docs",
            "replace_stage_vectors",
            serde_json::json!({"id":"accepted-cap","part":0,"records":[],"vectors":[]}),
            generation,
        ))
    };
    let first = futures::poll!(operation.as_mut());
    if first.is_ready() {
        drop(operation);
        drop(waiters);
        drop(restore);
        manager.graceful_shutdown().await;
        panic!("{kind}: an already accepted operation failed on the waiter cap: {first:?}");
    }
    if expire {
        let result = tokio::time::timeout(Duration::from_secs(6), operation.as_mut()).await;
        drop(operation);
        drop(waiters);
        drop(restore);
        manager.graceful_shutdown().await;
        assert_eq!(oplog.current_seq(), before, "expired work numbered a row");
        assert!(
            matches!(result, Ok(Err(FlapjackError::WriteAckTimeout))),
            "{kind}: accepted retries renewed their deadline: {result:?}"
        );
        return;
    }
    drop(waiters);
    receiver.recv().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), operation.as_mut()).await;
    drop(operation);
    let task = result
        .expect("background admission did not resume")
        .unwrap();
    let queued = receiver.recv().await.unwrap();
    let original = restore.original.clone();
    drop(restore);
    original.send(queued).await.unwrap();
    drop(original);
    manager.wait_for_write_durable(&task.id).await.unwrap();
    assert_eq!(
        oplog.current_seq(),
        before + 1,
        "capacity retry admitted twice"
    );
    assert!(manager.get_document("docs", "seed").unwrap().is_some());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review2_accepted_settings_retry_the_full_waiter_cap() {
    accepted_metadata_capacity("settings", false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review2_accepted_replace_job_retries_the_full_waiter_cap() {
    accepted_metadata_capacity("replace", false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review2_accepted_settings_retries_keep_one_deadline() {
    accepted_metadata_capacity("settings", true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_review2_accepted_replace_retries_keep_one_deadline() {
    accepted_metadata_capacity("replace", true).await;
}

/// With the pipeline on, a partial update waits for queue space beside the
/// other waiting HA writes (here it takes the fourth waiter place) instead of
/// answering 429 while they hold every freed slot, then applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline5_partial_update_waits_for_capacity_beside_other_waiters() {
    use crate::index::partial_update::{PartialPatch, RecordPatches};
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let seed = serde_json::json!({"objectID": "counted", "count": 1});
    manager
        .add_documents_durable("docs", vec![Document::from_json(&seed).unwrap()])
        .await
        .unwrap();
    let (restore, mut receiver) = full_queue(&manager);
    let mut others = Vec::new();
    for _ in 0..3 {
        let mut waiter = Box::pin(manager.admit_ha_document_actions("docs", Vec::new()));
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        others.push(waiter);
    }
    let increment = serde_json::json!({"count": {"_operation": "Increment", "value": 1}});
    let patch = RecordPatches::new(
        "counted",
        vec![PartialPatch {
            body: increment.as_object().unwrap().clone(),
            create_if_not_exists: true,
            position: None,
        }],
    );
    let mut patching =
        Box::pin(manager.apply_document_changes_wait("docs", vec![], vec![], vec![patch]));
    let first_poll = futures::poll!(patching.as_mut());
    assert!(
        first_poll.is_pending(),
        "a partial update must wait for capacity, got {first_poll:?}"
    );
    drop(others);
    receiver.recv().await.unwrap();
    let (admitted, ()) = tokio::join!(patching, async move {
        let queued = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            queued.actions.as_slice(),
            [crate::index::write_queue::WriteAction::PartialUpdate(_)]
        ));
        let original = restore.original.clone();
        drop(restore);
        original.send(queued).await.unwrap();
    });
    let task = admitted.unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let record = manager.get_document("docs", "counted").unwrap().unwrap();
    assert_eq!(record.to_json()["count"], serde_json::json!(2));
    tokio::time::timeout(Duration::from_secs(10), manager.graceful_shutdown())
        .await
        .expect("owned queue did not drain after test senders were dropped");
}
