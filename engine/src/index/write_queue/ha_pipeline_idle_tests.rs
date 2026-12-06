//! Idle stage wakeups must be events, including failure and writer contention.
use super::*;
use crate::index::ha_log::tests::{capture_writer_fixture, Credentials};
use crate::index::memory::{MemoryBudget, MemoryBudgetConfig};
use crate::IndexManager;
use std::future::Future;
use std::task::{Context, Poll, Wake, Waker};

#[derive(Default)]
struct WakeCount(AtomicUsize);
impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn assert_both_stage_receivers_wake(shared: &Shared) {
    let first_count = Arc::new(WakeCount::default());
    let second_count = Arc::new(WakeCount::default());
    let first_waker = Waker::from(Arc::clone(&first_count));
    let second_waker = Waker::from(Arc::clone(&second_count));
    let mut first = std::pin::pin!(shared.context.pipeline_held());
    let mut second = std::pin::pin!(shared.context.pipeline_held());
    assert!(matches!(
        first.as_mut().poll(&mut Context::from_waker(&first_waker)),
        Poll::Pending
    ));
    assert!(matches!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker)),
        Poll::Pending
    ));
    shared.fail(FlapjackError::Io("stage failure wake control".into()));
    assert!(first_count.0.load(Ordering::Relaxed) > 0);
    assert!(second_count.0.load(Ordering::Relaxed) > 0);
    assert!(first
        .as_mut()
        .poll(&mut Context::from_waker(&first_waker))
        .is_ready());
    assert!(second
        .as_mut()
        .poll(&mut Context::from_waker(&second_waker))
        .is_ready());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_failure_wakes_both_registered_stage_receivers_without_timer() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let shared = Shared {
        context: log.index_context("docs").unwrap(),
        oplog: Arc::clone(&oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), "docs").unwrap()),
        tasks: Arc::new(dashmap::DashMap::new()),
        cancellation: write_queue_cancellation_channel().0,
        applied: AtomicU64::new(oplog.current_seq()),
        bytes: AtomicUsize::new(0),
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    };
    assert_both_stage_receivers_wake(&shared);
    // An earlier failure must also be visible to a receiver not yet polled.
    assert!(shared.context.pipeline_held().now_or_never().is_some());
    manager.graceful_shutdown().await;
}

struct PipelineSelection(Option<std::ffi::OsString>);
impl PipelineSelection {
    fn on() -> Self {
        let old = std::env::var_os("FLAPJACK_HA_PIPELINE");
        std::env::set_var("FLAPJACK_HA_PIPELINE", "1");
        Self(old)
    }
}
impl Drop for PipelineSelection {
    fn drop(&mut self) {
        match &self.0 {
            Some(old) => std::env::set_var("FLAPJACK_HA_PIPELINE", old),
            None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
        }
    }
}

fn install_budget(manager: &IndexManager, tenant: &str, budget: Arc<MemoryBudget>) {
    let index =
        crate::index::Index::open_with_budget(manager.base_path.join(tenant), budget).unwrap();
    manager.loaded.insert(tenant.into(), Arc::new(index));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_idle_holder_yields_on_a_real_writer_waiter_event() {
    let _credentials = Credentials::local();
    let _pipeline = PipelineSelection::on();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let budget = Arc::new(MemoryBudget::new(MemoryBudgetConfig {
        max_concurrent_writers: 1,
        ..Default::default()
    }));
    install_budget(&manager, "docs", Arc::clone(&budget));
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"idle-holder", "marker":"accepted"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    // No later work is sent to this holder. Only the global waiter can wake it.
    let source_seq = manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .current_seq();
    let other_root = tempfile::tempdir().unwrap();
    let other = IndexManager::new(other_root.path());
    other.create_tenant("waiting").unwrap();
    install_budget(&other, "waiting", Arc::clone(&budget));
    assert_eq!(
        budget.active_writers(),
        1,
        "idle holder released before the waiter started"
    );
    let before = budget.writer_waiter_registration_count();
    let task = other
        .add_documents(
            "waiting",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"other", "marker":"accepted-other"
            }))
            .unwrap()],
        )
        .unwrap();
    let registered = tokio::time::timeout(Duration::from_secs(2), async {
        while budget.writer_waiter_registration_count() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let completed = tokio::time::timeout(
        Duration::from_secs(2),
        other.wait_for_write_durable(&task.id),
    )
    .await;
    let progressed = matches!(completed, Ok(Ok(())));
    let source_unchanged = manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .current_seq()
        == source_seq;
    // Cleanup releases the holder even when the event is deliberately removed.
    manager.graceful_shutdown().await;
    other.wait_for_write_durable(&task.id).await.unwrap();
    other.graceful_shutdown().await;
    let fresh_root = tempfile::tempdir().unwrap();
    let fresh = IndexManager::new(fresh_root.path());
    fresh.create_tenant("docs").unwrap();
    fresh.enable_ha_log(log.config.clone()).await.unwrap();
    assert_eq!(
        fresh
            .get_document("docs", "idle-holder")
            .unwrap()
            .unwrap()
            .fields["marker"]
            .as_text(),
        Some("accepted")
    );
    fresh.graceful_shutdown().await;
    let reopened = IndexManager::new(other_root.path());
    assert_eq!(
        reopened
            .get_document("waiting", "other")
            .unwrap()
            .unwrap()
            .fields["marker"]
            .as_text(),
        Some("accepted-other")
    );
    reopened.graceful_shutdown().await;
    assert!(
        registered && source_unchanged,
        "fixture did not establish a real waiter against an idle holder"
    );
    assert!(
        progressed,
        "idle holder needed another task or timer before surrendering capacity"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn pipeline_document_task_logs_and_releases_write_phase_times() {
    use super::super::timing;
    use tracing::instrument::WithSubscriber;
    let _credentials = Credentials::local();
    let _pipeline = PipelineSelection::on();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = capture_writer_fixture(root.path()).await;
    let (capture, dispatch) = timing::tests::Capture::new("docs");
    let task = timing::scope_request(Instant::now(), None, Duration::ZERO, async {
        let task = manager
            .add_documents(
                "docs",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"phase-owner","title":"timed"}),
                )
                .unwrap()],
            )
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        task
    })
    .with_subscriber(dispatch)
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let completed = manager.get_task(&task.id).unwrap();
            assert!(!matches!(completed.status, TaskStatus::Failed(_)));
            if matches!(completed.status, TaskStatus::Succeeded) && !capture.events().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("task must publish and emit its completed phase line");
    for id in [&task.id, &task.numeric_id.to_string()] {
        assert!(manager.get_task(id).unwrap().write_timing.is_none());
    }
    assert!(manager
        .get_document("docs", "phase-owner")
        .unwrap()
        .is_some());
    let events = capture.events();
    assert_eq!(events.len(), 1);
    for name in [
        "oplog_sync_ms",
        "commit_ms",
        "publication_ms",
        "ha_reader_refresh_ms",
    ] {
        assert!(events[0][name].parse::<f64>().unwrap() > 0.0, "{events:?}");
    }
    assert!(!events[0].contains_key("reader_reload_ms"));
    assert_eq!(events[0]["client_gone"], "false");
    timing::tests::assert_accounted(&events[0]);
    manager.graceful_shutdown().await;
}
