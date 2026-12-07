use super::*;
use std::collections::BTreeMap;
use tracing::instrument::WithSubscriber;
use tracing::{
    field::{Field, Visit},
    Event, Subscriber,
};
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    Layer,
};

#[derive(Clone, Default)]
pub(crate) struct Capture(Arc<Mutex<Vec<BTreeMap<String, String>>>>, String);
type CompletionCheck = Arc<dyn Fn() -> bool + Send + Sync>;
type CompletionProbe = Option<(String, CompletionCheck)>;
static CHECK: std::sync::OnceLock<Mutex<CompletionProbe>> = std::sync::OnceLock::new();
pub(crate) struct CheckGuard;
impl Drop for CheckGuard {
    fn drop(&mut self) {
        *CHECK.get().unwrap().lock().unwrap() = None;
    }
}
struct Fields(BTreeMap<String, String>);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(
            field.name().into(),
            format!("{value:?}").trim_matches('"').into(),
        );
    }
}
impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        if fields
            .0
            .get("message")
            .is_some_and(|s| s == "Slow document write")
        {
            let check = CHECK.get_or_init(Default::default).lock().unwrap().clone();
            if let Some((index, check)) = check {
                if fields.0.get("index") == Some(&index) {
                    fields
                        .0
                        .insert("completion_visible".into(), check().to_string());
                }
            }
            self.0.lock().unwrap().push(fields.0);
        }
    }
}
impl Capture {
    pub(crate) fn new(index: &str) -> (Self, tracing::Dispatch) {
        static GLOBAL: std::sync::OnceLock<(Capture, tracing::Dispatch)> =
            std::sync::OnceLock::new();
        let (capture, dispatch) = GLOBAL.get_or_init(|| {
            let capture = Self::default();
            let dispatch =
                tracing::Dispatch::new(tracing_subscriber::registry().with(capture.clone()));
            tracing::dispatcher::set_global_default(dispatch.clone()).unwrap();
            (capture, dispatch)
        });
        (Self(Arc::clone(&capture.0), index.into()), dispatch.clone())
    }
    pub(crate) fn events(&self) -> Vec<BTreeMap<String, String>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.get("index") == Some(&self.1))
            .cloned()
            .collect()
    }
    pub(crate) fn check_completion(&self, check: CompletionCheck) -> CheckGuard {
        *CHECK.get_or_init(Default::default).lock().unwrap() = Some((self.1.clone(), check));
        CheckGuard
    }
}
pub(crate) fn assert_accounted(event: &BTreeMap<String, String>) {
    let total = event["total_ms"].parse::<f64>().unwrap();
    let sum: f64 = event
        .iter()
        .filter(|(key, _)| key.ends_with("_ms") && key.as_str() != "total_ms")
        .map(|(_, value)| value.parse::<f64>().unwrap())
        .sum();
    if event.get("overlap").map(String::as_str) == Some("true") {
        assert!(
            sum > total,
            "overlap must retain the measured excess: {event:?}"
        );
        assert_eq!(event["unattributed_ms"].parse::<f64>().unwrap(), 0.0);
    } else {
        assert!(
            (sum - total).abs() <= 0.001,
            "phase sum {sum} differs from total {total}: {event:?}"
        );
    }
}
#[test]
fn production_threshold_is_one_second() {
    assert_eq!(SLOW_WRITE_THRESHOLD, Duration::from_secs(1));
}

#[test]
fn overlapping_native_steps_are_not_silently_dropped() {
    let start = Instant::now();
    let (capture, dispatch) = Capture::new("overlap_steps");
    let _subscriber = tracing::dispatcher::set_default(&dispatch);
    let mut active = active_at(start, start);
    active.index = "overlap_steps".into();
    emit(
        &active,
        WriteTiming {
            batch_started_at: Some(start),
            commit: Duration::from_millis(40),
            reader_reload: Duration::from_millis(7),
            ..Default::default()
        },
        start + Duration::from_millis(30),
        "succeeded",
    );
    let events = capture.events();
    assert_eq!(events[0].get("commit_ms").map(String::as_str), Some("40.0"));
    assert_eq!(
        events[0].get("reader_reload_ms").map(String::as_str),
        Some("7.0")
    );
    assert_eq!(events[0].get("overlap").map(String::as_str), Some("true"));
    assert_eq!(events[0]["unattributed_ms"].parse::<f64>().unwrap(), 0.0);
}

#[test]
fn native_document_indexing_is_a_named_step() {
    let start = Instant::now();
    let (capture, dispatch) = Capture::new("indexing_step");
    let _subscriber = tracing::dispatcher::set_default(&dispatch);
    let mut active = active_at(start, start);
    active.index = "indexing_step".into();
    BATCH_TIMING.sync_scope(
        Cell::new(WriteTiming {
            batch_started_at: Some(start),
            ..Default::default()
        }),
        || {
            observe("prepare_batch", Duration::from_millis(9));
            emit(
                &active,
                BATCH_TIMING.with(Cell::get),
                start + Duration::from_millis(20),
                "succeeded",
            );
        },
    );
    assert_eq!(
        capture.events()[0].get("indexing_ms").map(String::as_str),
        Some("9.0")
    );
}

#[tokio::test]
async fn all_batch_tasks_are_terminal_before_the_first_log_is_written() {
    let root = tempfile::tempdir().unwrap();
    let tenant = "log_after_batch";
    let index = Arc::new(crate::index::Index::create_in_dir(root.path().join(tenant)).unwrap());
    let gate = Arc::new(super::super::WriteQueueWorkerGate::closed());
    let (tx, worker, tasks) = super::super::tests::setup_write_queue_with_index_and_overrides(
        &root,
        tenant,
        index,
        super::super::WriteQueueTestOverrides {
            batch_size: Some(2),
            worker_start_gate: Some(Arc::clone(&gate)),
            ..Default::default()
        },
    );
    let (capture, dispatch) = Capture::new(tenant);
    scope_request(Instant::now(), None, Duration::ZERO, async {
        let mut ids = Vec::new();
        for number in 1..=2 {
            let id = format!("task_docs_log_{number}");
            let mut info = crate::types::TaskInfo::new(id.clone(), number, 1);
            info.write_timing = admitted(tenant, &id, number, 1);
            tasks.insert(id.clone(), info.clone());
            tasks.insert(number.to_string(), info);
            ids.push(id.clone());
            tx.try_send(super::super::WriteOp {
                task_id: id,
                actions: vec![super::super::WriteAction::Add(
                    crate::types::Document::from_json(
                        &serde_json::json!({"objectID":number.to_string()}),
                    )
                    .unwrap(),
                )],
            })
            .unwrap();
        }
        let check_tasks = Arc::clone(&tasks);
        let _check = capture.check_completion(Arc::new(move || {
            ids.iter().all(|id| {
                matches!(
                    check_tasks.get(id).unwrap().status,
                    crate::types::TaskStatus::Succeeded
                )
            })
        }));
        drop(tx);
        gate.release();
        worker.await.unwrap().unwrap();
    })
    .with_subscriber(dispatch)
    .await;
    let events = capture.events();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|e| e.get("completion_visible").map(String::as_str) == Some("true")),
        "{events:?}"
    );
}
#[test]
fn stored_task_timing_is_optional_pointer_sized() {
    let task = crate::types::TaskInfo::new("task_docs_size".into(), 1, 1);
    assert!(std::mem::size_of_val(&task.write_timing) <= std::mem::size_of::<usize>());
}

#[tokio::test]
async fn publication_failure_keeps_elapsed_phase() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    let tenant = "publication_failure_timing";
    manager.create_tenant(tenant).unwrap();
    let fault = super::super::fail_next_finalization_for_test(
        tenant,
        super::super::FinalizationFaultPoint::BeforeCommittedSeqPublication,
    );
    let (capture, dispatch) = Capture::new(tenant);
    let task = scope_request(Instant::now(), None, Duration::ZERO, async {
        let task = manager
            .add_documents(
                tenant,
                vec![crate::types::Document::from_json(
                    &serde_json::json!({"objectID":"failed-publication"}),
                )
                .unwrap()],
            )
            .unwrap();
        assert!(manager.wait_for_write_durable(&task.id).await.is_err());
        task
    })
    .with_subscriber(dispatch)
    .await;
    assert!(fault.was_triggered());
    for id in [&task.id, &task.numeric_id.to_string()] {
        let failed = manager.get_task(id).unwrap();
        assert!(matches!(failed.status, crate::types::TaskStatus::Failed(_)));
        assert!(
            failed.write_timing.is_none(),
            "terminal aliases must release timing"
        );
    }
    // The slow line is emitted after the failed status is visible, as on the
    // success path (`completion_visible`), so a waiter can wake before it.
    tokio::time::timeout(Duration::from_secs(10), async {
        while capture.events().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed task must emit its slow-write line");
    let events = capture.events();
    assert_eq!(events.len(), 1);
    assert!(events[0]["publication_ms"].parse::<f64>().unwrap() > 0.0);
    assert_eq!(events[0]["client_gone"], "false");
    assert_accounted(&events[0]);
}

fn active_at(started: Instant, admitted: Instant) -> ActiveTask {
    ActiveTask {
        request: Arc::new(RequestContext {
            started,
            threshold: Duration::ZERO,
            bytes: None,
            client_gone: AtomicBool::new(false),
        }),
        admitted,
        before_task: Duration::ZERO,
        numbering_preparation: Duration::ZERO,
        numbering_sync: Duration::ZERO,
        id: "task_docs_test".into(),
        numeric: 1,
        index: "docs".into(),
        count: 1,
    }
}
#[test]
fn late_group_preparation_counts_only_the_admitted_tasks_overlap() {
    let start = Instant::now();
    let admitted = start + Duration::from_millis(100);
    let timing = TaskTiming(Mutex::new(Some(active_at(start, admitted))));
    timing.numbered(
        start + Duration::from_millis(50),
        Duration::from_millis(75),
        Duration::from_millis(5),
    );
    let guard = timing.0.lock().unwrap();
    let active = guard.as_ref().unwrap();
    assert_eq!(active.numbering_preparation, Duration::from_millis(25));
    let batch = WriteTiming {
        batch_started_at: Some(admitted + Duration::from_millis(40)),
        commit: Duration::from_millis(10),
        ..Default::default()
    };
    let finished = admitted + Duration::from_millis(60);
    let (queue, unattributed, overlap) = parts(active, batch, finished);
    assert!(!overlap);
    assert_eq!(queue, Some(Duration::from_millis(10)));
    assert_eq!(
        active.admitted.duration_since(start)
            + queue.unwrap()
            + active.numbering_preparation
            + active.numbering_sync
            + batch.commit
            + unattributed,
        finished.duration_since(start)
    );
}
#[test]
fn overlapping_numbering_is_retained_and_marked() {
    let start = Instant::now();
    let mut active = active_at(start, start);
    active.numbering_preparation = Duration::from_millis(20);
    active.numbering_sync = Duration::from_millis(5);
    let batch = WriteTiming {
        batch_started_at: Some(start + Duration::from_millis(10)),
        commit: Duration::from_millis(10),
        ..Default::default()
    };
    let finished = start + Duration::from_millis(30);
    let (queue, unattributed, overlap) = parts(&active, batch, finished);
    assert_eq!(queue, Some(Duration::ZERO));
    assert!(overlap);
    assert_eq!(unattributed, Duration::ZERO);
    assert_eq!(active.numbering_preparation, Duration::from_millis(20));
    assert_eq!(active.numbering_sync, Duration::from_millis(5));
}

#[tokio::test]
async fn a_below_threshold_finished_task_releases_both_aliases() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("release").unwrap();
    let (capture, dispatch) = Capture::new("release");
    let task = scope_request(Instant::now(), None, Duration::MAX, async {
        let task = manager
            .add_documents(
                "release",
                vec![
                    crate::types::Document::from_json(&serde_json::json!({"objectID":"one"}))
                        .unwrap(),
                ],
            )
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        task
    })
    .with_subscriber(dispatch)
    .await;
    for id in [&task.id, &task.numeric_id.to_string()] {
        assert!(manager.get_task(id).unwrap().write_timing.is_none());
    }
    assert!(capture.events().is_empty());
    assert!(manager.get_document("release", "one").unwrap().is_some());
}
