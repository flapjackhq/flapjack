//! Pending waits must react to cancellation without advancing a timer.
use super::*;
use crate::index::ha_log::tests::{capture_writer_fixture, Credentials};
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

async fn cancellation_reaches_pending_wait(kind: &str) {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    assert!(oplog.current_seq() > 0);
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::new(dashmap::DashMap::new()),
        cancellation,
        applied: AtomicU64::new(0),
        bytes: AtomicUsize::new(1),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    };
    let empty_group = || {
        Apply::Rows(Box::new(Group {
            rows: Vec::new(),
            tasks: Vec::new(),
            settings: None,
            bytes: 0,
        }))
    };
    let (tx, _rx) = mpsc::channel(1);
    assert!(tx.send(empty_group()).await.is_ok());
    let (_reply_owner, reply) = tokio::sync::oneshot::channel();
    let mut waiting: Pin<Box<dyn Future<Output = Result<()>> + '_>> = match kind {
        "channel" => Box::pin(send(&tx, empty_group(), &shared)),
        "watermark" => Box::pin(drain(&oplog, &shared)),
        "barrier" => Box::pin(barrier_reply(reply, &shared)),
        "bytes" => Box::pin(wait_for_space(UNAPPLIED_BYTES, &shared)),
        _ => unreachable!(),
    };
    // Poll the real operation into its blocked state, then deliver the event.
    // No sleep or elapsed-time inference stands in for cancellation delivery.
    let pending = matches!(futures::poll!(waiting.as_mut()), Poll::Pending);
    shared.cancellation.cancel();
    let stopped = matches!(
        futures::poll!(waiting.as_mut()),
        Poll::Ready(Err(FlapjackError::IndexPaused(_)))
    );
    drop(waiting);
    manager.graceful_shutdown().await;
    assert!(pending, "{kind} did not reach its real blocked wait");
    assert!(
        stopped,
        "{kind} ignored cancellation until an unrelated event or timer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_wait_cancel_channel_reservation() {
    cancellation_reaches_pending_wait("channel").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_wait_cancel_applied_watermark() {
    cancellation_reaches_pending_wait("watermark").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_wait_cancel_metadata_barrier_reply() {
    cancellation_reaches_pending_wait("barrier").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_wait_cancel_unapplied_bytes() {
    cancellation_reaches_pending_wait("bytes").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_cancel_idle_has_no_hold_or_recovery_requirement() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::new(dashmap::DashMap::new()),
        cancellation,
        applied: AtomicU64::new(oplog.current_seq()),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    };
    shared.cancellation.cancel();
    let error = shared.check().unwrap_err();
    shared.fail(error);
    let healthy = shared.context.pipeline_check().is_ok();
    let recovery = oplog.recovery_required();
    manager.graceful_shutdown().await;
    assert!(!recovery, "idle cancellation poisoned finalization");
    assert!(
        healthy,
        "idle cancellation held a generation with no numbered work"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_cancel_after_permit_before_effect_does_not_require_recovery() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::new(dashmap::DashMap::new()),
        cancellation,
        applied: AtomicU64::new(oplog.current_seq()),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    };
    let before = oplog.current_seq();
    let mut permit = oplog.acquire_finalization().await.unwrap();
    shared.cancellation.cancel();
    let refused = check_before_apply(&shared, &mut permit).is_err();
    drop(permit);
    let recovery = oplog.recovery_required();
    let unchanged = oplog.current_seq() == before;
    manager.graceful_shutdown().await;
    assert!(
        refused && unchanged,
        "cancel crossed the pre-effect boundary"
    );
    assert!(
        !recovery,
        "a permit cancelled before any effect was marked unsafe"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_cancel_closed_channels_check_unsettled_tasks_before_success() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let tasks = Arc::new(dashmap::DashMap::new());
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::clone(&tasks),
        cancellation,
        applied: AtomicU64::new(oplog.current_seq()),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(true),
    };
    shared.cancellation.cancel();
    assert!(finish_result(&shared, Ok(())).is_ok());
    assert!(shared.context.pipeline_check().is_ok());
    let mut foreign = TaskInfo::new("task_docs_other_queued".into(), 100, 1);
    foreign.status = TaskStatus::Processing;
    tasks.insert(foreign.id.clone(), foreign);
    assert!(
        finish_result(&shared, Ok(())).is_ok(),
        "another tenant's replay held this queue"
    );
    assert!(shared.context.pipeline_check().is_ok());
    let mut queued = TaskInfo::new("task_docs_queued".into(), 99, 1);
    queued.ha_registration_generation = Some(shared.context.generation());
    tasks.insert(queued.id.clone(), queued);
    let failed = finish_result(&shared, Ok(())).is_err();
    let held = shared.context.pipeline_check().is_err();
    manager.graceful_shutdown().await;
    assert!(failed && held, "channel closure hid cancelled queued work");
}

struct TestEnvironment(&'static str, Option<std::ffi::OsString>);
impl TestEnvironment {
    fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let before = std::env::var_os(name);
        std::env::set_var(name, value);
        Self(name, before)
    }
}
impl Drop for TestEnvironment {
    fn drop(&mut self) {
        match &self.1 {
            Some(value) => std::env::set_var(self.0, value),
            None => std::env::remove_var(self.0),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_cancel_unnumbered_replay_holds_and_releases_real_waiter() {
    let _credentials = Credentials::local();
    let _pipeline = TestEnvironment::set("FLAPJACK_HA_PIPELINE", "1");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    let gate = root.path().join("before-numbering");
    let _gate = TestEnvironment::set("FLAPJACK_HA_TEST_DOCUMENT_GATE", &gate);
    let source = OpLogEntry {
        seq: before + 1,
        timestamp_ms: 1,
        node_id: "source-writer".into(),
        tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: serde_json::json!({"objectID":"queued-replay","body":{"objectID":"queued-replay","marker":"source-row"}}),
    };
    let replay_manager = Arc::clone(&manager);
    let mut replay =
        tokio::spawn(async move { replay_manager.replay_ha_entries("docs", &[source]).await });
    let reached = tokio::time::timeout(Duration::from_secs(2), async {
        while !gate.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let tasks = Arc::new(dashmap::DashMap::new());
    for task in manager.tenant_tasks_snapshot_for_test("docs") {
        tasks.insert(task.id.clone(), task);
    }
    let replay_without_generation = tasks.iter().any(|task| {
        task.ha_registration_generation.is_none() && task.status == TaskStatus::Enqueued
    });
    let store = Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap());
    let no_admission = store.load_records().unwrap().is_empty();
    let no_rows = oplog.current_seq() == before;
    let pending = matches!(futures::poll!(&mut replay), Poll::Pending);
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: store,
        tasks,
        cancellation,
        applied: AtomicU64::new(before),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(true),
    };
    manager.write_task_handles.get("docs").unwrap().abort();
    shared.cancellation.cancel();
    let refused = finish_result(&shared, Ok(())).is_err();
    let held = shared.context.pipeline_check().is_err();
    let settled = tokio::time::timeout(Duration::from_secs(2), &mut replay).await;
    let released = matches!(settled, Ok(Ok(Err(_))));
    if !replay.is_finished() {
        replay.abort();
        let _ = replay.await;
    }
    std::fs::write(gate.with_extension("release"), b"continue\n").unwrap();
    manager.graceful_shutdown().await;
    assert!(
        reached && pending && no_admission && no_rows && replay_without_generation,
        "fixture must hold a real admitted replay before numbering without durable admission"
    );
    assert!(
        refused && held && released,
        "queued replay was called idle: refused={refused} held={held} waiter_released={released}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_cancel_known_no_row_settles_before_final_hold_decision() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let (cancellation, _receiver) = write_queue_cancellation_channel();
    let tasks = Arc::new(dashmap::DashMap::new());
    let context = log.index_context("docs").unwrap();
    let mut pending = TaskInfo::new("task_docs_metadata".into(), 99, 1);
    pending.ha_registration_generation = Some(context.generation());
    pending.status = TaskStatus::Processing;
    tasks.insert(pending.id.clone(), pending);
    let shared = Shared {
        context,
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::clone(&tasks),
        cancellation,
        applied: AtomicU64::new(oplog.current_seq()),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    };
    shared.cancellation.cancel();
    // NUMBERING sees cancellation before APPLY finishes a known-no-row refusal.
    let error = shared.fail(cancelled_error());
    let held_before_settlement = shared.context.pipeline_check().is_err();
    tasks.alter("task_docs_metadata", |_, mut task| {
        task.status = TaskStatus::Failed("cancelled before append".into());
        task
    });
    let clean = finish_result(&shared, Err(error)).is_ok();
    let healthy = shared.context.pipeline_check().is_ok();
    manager.graceful_shutdown().await;
    assert!(!held_before_settlement && clean && healthy,
        "no-row settlement raced into a permanent hold: early={held_before_settlement} clean={clean} healthy={healthy}");
}
