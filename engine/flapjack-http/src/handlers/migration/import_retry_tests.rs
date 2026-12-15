//! Repeat one private import batch after a real unknown acknowledgment.
use super::*;
use crate::handlers::migration::bulk_build::DocumentWaitTestHooks;
use crate::handlers::migration::spool::SpoolLimits;
use flapjack::index::manager::publication::PublicationTransactionId;
use flapjack::index::manager::replacement_overlay_test_support::{hold_http_queue, HttpQueueHold};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use tempfile::TempDir;
use tokio::sync::Notify;

fn writer(root: &TempDir) -> DocumentBatchWriter {
    let manager = IndexManager::new(root.path().join("staging"));
    manager.create_tenant("records").unwrap();
    let spool = SpoolStore::new(root.path(), SpoolLimits::default()).unwrap();
    let job = uuid::Uuid::new_v4();
    spool.create_migration_phase(job).unwrap();
    DocumentBatchWriter {
        staging_manager: manager,
        staging_tenant: "records".into(),
        publication_transaction_id: PublicationTransactionId::new("retry-test").unwrap(),
        cancellation: MigrationCancellationCheck::new(&spool, job),
        retry_cap: Duration::from_secs(1),
        last_admission: Default::default(),
        before_write: None,
        document_wait: None,
    }
}

fn record(title: &str) -> Vec<Document> {
    vec![Document::from_json(&json!({"objectID":"one", "title":title,
        "meta":{"z":1,"a":2}}))
    .unwrap()]
}

fn count(writer: &DocumentBatchWriter) -> u64 {
    writer
        .staging_manager
        .get_or_load("records")
        .unwrap()
        .reader()
        .searcher()
        .num_docs()
}

fn settled(result: Result<Option<TaskInfo>, DocumentWriteError>) -> TaskInfo {
    result
        .unwrap_or_else(|error| panic!("batch did not settle: {:?}", error.into_migrate_error()))
        .expect("batch must not be cancelled")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_retry_reuses_batch_after_real_uncertain_acknowledgment() {
    let root = TempDir::new().unwrap();
    let mut writer = writer(&root);
    let held = Arc::new(Mutex::new(None::<HttpQueueHold>));
    let capture = held.clone();
    let expiry = Arc::new(Notify::new());
    let expire_on_timeout = expiry.clone();
    let timeouts = Arc::new(AtomicUsize::new(0));
    let observed = timeouts.clone();
    writer.document_wait = Some(DocumentWaitTestHooks {
        before_admission: Arc::new(move |manager, tenant| {
            *capture.lock().unwrap() = Some(hold_http_queue(manager, tenant, false));
        }),
        on_timeout: Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            expire_on_timeout.notify_one();
        }),
        observation_timeout: Duration::from_millis(25),
        settle_expiry: Some(expiry),
        observation_gate: None,
    });
    let batch = record("original");
    let first = tokio::time::timeout(Duration::from_secs(10), writer.write_and_settle(&batch, 1))
        .await
        .unwrap();
    let Err(DocumentWriteError::Stalled(pending)) = first else {
        panic!("a real admitted but held write must end with an uncertain acknowledgment")
    };
    assert!(
        timeouts.load(Ordering::SeqCst) > 0,
        "the real durable waiter must time out"
    );
    let tasks = writer
        .staging_manager
        .tenant_tasks_snapshot_for_test("records");
    assert_eq!(tasks.len(), 1);
    let admitted = &tasks[0];
    assert_eq!(pending.task_id, Some(admitted.numeric_id));
    assert_eq!(admitted.status, TaskStatus::Enqueued);
    assert_eq!(count(&writer), 0);
    let mut hold = held.lock().unwrap().take().unwrap();
    hold.resume_admitted().await;
    drop(hold);
    writer
        .staging_manager
        .wait_for_write_durable(&admitted.id)
        .await
        .unwrap();
    assert_eq!(count(&writer), 1);
    writer.document_wait = None;
    // A separately decoded, identical batch may have different object-key order.
    let same = vec![Document::from_json(&json!({"meta":{"a":2,"z":1},
        "title":"original","objectID":"one"}))
    .unwrap()];
    for _ in 0..2 {
        let retried = settled(writer.write_and_settle(&same, 1).await);
        assert_eq!(
            count(&writer),
            1,
            "a resent uncertain batch must not insert a second physical row"
        );
        assert_eq!(
            retried.id, admitted.id,
            "the batch identity retains its original task"
        );
        assert_eq!(
            writer
                .staging_manager
                .tenant_tasks_snapshot_for_test("records")
                .len(),
            1
        );
    }
    writer.staging_manager.graceful_shutdown().await;
}

#[tokio::test]
async fn import_retry_identity_cannot_acknowledge_changed_records() {
    let root = TempDir::new().unwrap();
    let writer = writer(&root);
    settled(writer.write_and_settle(&record("original"), 1).await);
    let changed = writer.write_and_settle(&record("changed"), 1).await;
    assert!(matches!(changed,
        Err(DocumentWriteError::Other(FlapjackError::InvalidDocument(ref message)))
            if message == "import batch identity reused with different records"));
    assert_eq!(count(&writer), 1);
    let stored = writer
        .staging_manager
        .get_document("records", "one")
        .unwrap()
        .unwrap();
    assert_eq!(stored.to_json()["title"], "original");
    writer.staging_manager.graceful_shutdown().await;
}

#[tokio::test]
async fn import_retry_rejected_commit_is_never_a_successful_batch() {
    let root = TempDir::new().unwrap();
    let writer = writer(&root);
    let _poison = flapjack::index::document::panic_on_conversion_for_test("import-retry-rejected");
    let batch =
        vec![
            Document::from_json(&json!({"objectID":"import-retry-rejected", "title":"rejected"}))
                .unwrap(),
        ];
    for _ in 0..2 {
        assert!(matches!(
            writer.write_and_settle(&batch, 1).await,
            Err(DocumentWriteError::Failed(_, StatusCode::BAD_REQUEST))
        ));
        assert_eq!(count(&writer), 0);
        let tasks = writer
            .staging_manager
            .tenant_tasks_snapshot_for_test("records");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, TaskStatus::Succeeded);
        assert_eq!(tasks[0].rejected_count, 1);
    }
    writer.staging_manager.graceful_shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn import_digest_computed_once_despite_backpressure() {
    let root = TempDir::new().unwrap();
    let mut writer = writer(&root);
    writer.retry_cap = Duration::from_secs(2);
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    writer.before_write = Some(Arc::new(move |_| {
        if observed.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(FlapjackError::QueueFull);
        }
        Ok(())
    }));
    DIGEST_PROBE.with(|probe| probe.set((0, false)));
    let task = settled(
        writer
            .admit(
                &record("once"),
                PendingImportBatch {
                    batch_number: 1,
                    task_id: None,
                },
            )
            .await,
    );
    let computations = DIGEST_PROBE.with(|probe| probe.get().0);
    tokio::time::resume();
    writer
        .staging_manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap();
    writer.staging_manager.graceful_shutdown().await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "exercise a real retry");
    assert_eq!(
        computations, 1,
        "one batch must not be serialized and hashed per retry"
    );
}

/// Local evidence only: same 100k frozen input, real private writer, digest on/off.
#[tokio::test]
#[ignore = "bounded local 100000-record digest measurement"]
async fn import_digest_100000_record_measurement() {
    let input = std::path::PathBuf::from(
        std::env::var_os("ENGINE2_DIGEST_DATASET").expect("owned standard dataset"),
    );
    let mut paths: Vec<_> = std::fs::read_dir(input)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("batch_")
                && path.extension().is_some_and(|e| e == "json")
        })
        .collect();
    paths.sort();
    let batches: Vec<Vec<Document>> = paths
        .iter()
        .map(|path| {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            value["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|request| Document::from_json(&request["body"]).unwrap())
                .collect()
        })
        .collect();
    assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 100000);
    for skip in [true, false] {
        let root = TempDir::new().unwrap();
        let writer = writer(&root);
        DIGEST_PROBE.with(|probe| probe.set((0, skip)));
        let started = std::time::Instant::now();
        for (number, batch) in batches.iter().enumerate() {
            settled(writer.write_and_settle(batch, number + 1).await);
        }
        let seconds = started.elapsed().as_secs_f64();
        assert_eq!(count(&writer), 100000);
        writer.staging_manager.graceful_shutdown().await;
        println!("DIGEST_100K digest={} seconds={seconds:.6}", !skip);
        DIGEST_PROBE.with(|probe| probe.set((0, false)));
    }
}
