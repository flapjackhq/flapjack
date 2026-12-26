//! Stub summary for engine/src/index/manager/tests.rs.
use super::write::WriteAdmissionCheckpoint;
use super::*;
use crate::analytics::schema::SearchEvent;
use crate::analytics::{AnalyticsCollector, AnalyticsConfig};
use crate::index::memory::{MemoryBudget, MemoryBudgetConfig};
use crate::index::rules::GeneratedFacetFilter;
use crate::index::write_queue::admission::{
    WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket,
};
use crate::index::write_queue::{FinalizationFaultPoint, ReplicatedWriteOrigin, WriteOp};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_ENV_VAR: &str =
    "FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS";

struct TestEnvVarGuard {
    name: &'static str,
    previous_value: Option<std::ffi::OsString>,
}

impl TestEnvVarGuard {
    fn set(name: &'static str, value: &str) -> Self {
        let previous_value = std::env::var_os(name);
        std::env::set_var(name, value);
        Self {
            name,
            previous_value,
        }
    }
}

impl Drop for TestEnvVarGuard {
    fn drop(&mut self) {
        match self.previous_value.take() {
            Some(value) => std::env::set_var(self.name, value),
            None => std::env::remove_var(self.name),
        }
    }
}

struct WriteQueueWriterAcquireTimeoutEnvGuard {
    _inner: TestEnvVarGuard,
}

impl WriteQueueWriterAcquireTimeoutEnvGuard {
    fn set(value: &str) -> Self {
        Self {
            _inner: TestEnvVarGuard::set(WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_ENV_VAR, value),
        }
    }
}

/// The durable-write timeout env var is read per call by production code, so a
/// test that sets it shortens the deadline for every test running concurrently
/// in this binary. A serial_test key cannot fence that: siblings outside the
/// group — such as `write_path_exit_gate_on_local_standard_specimen` — never join it and
/// simply read the poisoned value, then fail closed with `WriteAckTimeout` about
/// a second into a write that had thirty. Narrow test timing belongs on
/// `wait_for_write_durable_with_timeout_for_test`, which takes the deadline as an
/// argument and touches no process state.
#[test]
fn manager_tests_never_mutate_the_process_wide_durable_write_timeout() {
    // Assembled at compile time so this guard does not match its own source.
    let process_wide_timeout_env_var = concat!("FLAPJACK_WRITE_DURABLE_", "TIMEOUT_MS");

    assert!(
        !include_str!("tests.rs").contains(process_wide_timeout_env_var),
        "{process_wide_timeout_env_var} is process-global; use \
         wait_for_write_durable_with_timeout_for_test for narrow test deadlines"
    );
}

struct TraversalEscapeDirGuard {
    path: PathBuf,
}

impl TraversalEscapeDirGuard {
    fn new(tmp: &TempDir, label: &str) -> (Self, String) {
        let salt = tmp
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "tmp".to_string());
        let escape_name = format!("{label}_{salt}");
        let path = tmp.path().join("..").join(&escape_name);
        (Self { path }, format!("../{escape_name}"))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TraversalEscapeDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_queue_test_document(object_id: &str, title: &str) -> Document {
    Document {
        id: object_id.to_string(),
        fields: HashMap::from([("title".to_string(), FieldValue::Text(title.to_string()))]),
    }
}

fn retained_channel_closed_count(tenant_id: &str) -> usize {
    crate::index::write_queue::writer_lifecycle_test_events(tenant_id)
        .iter()
        .filter(|event| event.reason == "channel_closed" && event.phase == "merge_quiesced")
        .count()
}

fn assert_retained_channel_closed_delta(tenant_id: &str, before: usize, message: &str) {
    let after = retained_channel_closed_count(tenant_id);
    assert_eq!(after, before + 1, "{message}");
}

fn assert_quiescence_before_publication(tenant_id: &str, publication_phase: &'static str) {
    let events = crate::index::write_queue::writer_lifecycle_test_events(tenant_id);
    let quiesced_sequence = events
        .iter()
        .find(|event| event.reason == "channel_closed" && event.phase == "merge_quiesced")
        .map(|event| event.sequence)
        .unwrap_or_else(|| {
            panic!(
                "tenant {tenant_id} must retain a channel_closed merge-quiesced event: {events:?}"
            )
        });
    let publication_sequence = events
        .iter()
        .find(|event| event.phase == publication_phase)
        .map(|event| event.sequence)
        .unwrap_or_else(|| {
            panic!(
                "tenant {tenant_id} must retain publication event {publication_phase}: {events:?}"
            )
        });
    assert!(
        quiesced_sequence < publication_sequence,
        "tenant {tenant_id} must merge-quiesce before {publication_phase}; events: {events:?}"
    );
}

fn assert_document_title(manager: &IndexManager, tenant_id: &str, object_id: &str, title: &str) {
    let document = manager
        .get_document(tenant_id, object_id)
        .unwrap()
        .unwrap_or_else(|| panic!("tenant {tenant_id} must contain document {object_id}"));
    assert_eq!(
        document.fields.get("title"),
        Some(&FieldValue::Text(title.to_string()))
    );
}

fn assert_tenant_document_count(manager: &IndexManager, tenant_id: &str, expected_count: usize) {
    let result = manager
        .search(tenant_id, "", None, None, expected_count + 1)
        .unwrap();
    assert_eq!(
        result.total, expected_count,
        "tenant {tenant_id} must expose exactly {expected_count} documents"
    );
}

fn assert_tenant_titles(manager: &IndexManager, tenant_id: &str, expected: &[(&str, &str)]) {
    assert_tenant_document_count(manager, tenant_id, expected.len());
    for (object_id, title) in expected {
        assert_document_title(manager, tenant_id, object_id, title);
    }
}

fn assert_searcher_count(manager: &IndexManager, tenant_id: &str, expected: u64) {
    assert_eq!(
        manager.tenant_doc_count(tenant_id),
        Some(expected),
        "tenant_doc_count must remain backed by the currently published searcher"
    );
}

fn tenant_root_files(root: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_file()))
        .map(|entry| PathBuf::from(entry.file_name()))
        .collect()
}

fn tenant_managed_files(manager: &IndexManager, tenant_id: &str) -> BTreeSet<PathBuf> {
    manager
        .get_or_load(tenant_id)
        .unwrap()
        .inner()
        .directory()
        .list_managed_files()
        .into_iter()
        .filter(|path| path != Path::new("meta.json"))
        .collect()
}

fn assert_no_stale_destination_root_files(
    destination_path: &Path,
    old_destination_files: &BTreeSet<PathBuf>,
) {
    let current_files = tenant_root_files(destination_path);
    let stale_files = current_files
        .intersection(old_destination_files)
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        stale_files.is_empty(),
        "replacement must not leave old destination segment files outside meta.json: {stale_files:?}"
    );
}

async fn wait_for_task_processing(manager: &IndexManager, task_id: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let task = manager.get_task(task_id).unwrap();
            match task.status {
                TaskStatus::Processing => return,
                TaskStatus::Succeeded | TaskStatus::Failed(_) => {
                    panic!("task {task_id} reached terminal state before the active-write window")
                }
                TaskStatus::Enqueued => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("task must enter Processing before the active-write window times out");
}

fn tenant_task_key_snapshot(manager: &IndexManager, tenant_id: &str) -> BTreeSet<String> {
    let prefix = format!("task_{}_", tenant_id);
    manager
        .tasks
        .iter()
        .filter(|entry| entry.value().id.starts_with(&prefix))
        .map(|entry| entry.key().clone())
        .collect()
}

fn tenant_task_snapshot_contains(manager: &IndexManager, tenant_id: &str, task_id: &str) -> bool {
    manager
        .tenant_tasks_snapshot_for_test(tenant_id)
        .iter()
        .any(|task| task.id == task_id)
}

fn task_key_snapshot(manager: &IndexManager) -> BTreeMap<String, TaskInfo> {
    manager
        .tasks
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect()
}

fn tenant_admission_record_count(base_path: &Path, tenant_id: &str) -> usize {
    let admission_path = base_path.join(tenant_id).join("write_admission");
    if !admission_path.is_dir() {
        return 0;
    }
    std::fs::read_dir(admission_path)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count()
}

fn write_admission_ticket(tenant_id: &str) -> WriteAdmissionTicket {
    WriteAdmissionTicket::new(tenant_id.to_string(), publication::PublicationEpoch(0))
}

fn write_corrupt_complete_admission_record(base_path: &Path, tenant_id: &str) {
    let admission_dir = base_path.join(tenant_id).join("write_admission");
    std::fs::create_dir_all(&admission_dir).unwrap();
    std::fs::write(
        admission_dir.join("00000000000000000001.json"),
        b"{not-json",
    )
    .unwrap();
}

#[test]
fn write_admission_checksum_round_trips_nested_float_payloads() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_float_checksum";
    std::fs::create_dir_all(temp_dir.path().join(tenant_id)).unwrap();
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    let documents: Vec<Document> = (0..400)
        .map(|doc_id| {
            let points = (0..128)
                .map(|offset| {
                    let jitter = offset as f64 * 0.00001;
                    FieldValue::Object(HashMap::from([
                        (
                            "lat".to_string(),
                            FieldValue::Float(40.7128 + doc_id as f64 * 0.0001 + jitter),
                        ),
                        (
                            "lng".to_string(),
                            FieldValue::Float(-74.0060 + doc_id as f64 * 0.0001 - jitter),
                        ),
                    ]))
                })
                .collect();
            Document {
                id: format!("doc{doc_id}"),
                fields: HashMap::from([
                    (
                        "title".to_string(),
                        FieldValue::Text("hello world".to_string()),
                    ),
                    ("_geoloc".to_string(), FieldValue::Array(points)),
                ]),
            }
        })
        .collect();

    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            "task_float_checksum".to_string(),
            1,
            400,
            vec![WriteAction::Upsert(Document {
                id: "batch".to_string(),
                fields: HashMap::from([(
                    "documents".to_string(),
                    FieldValue::Array(
                        documents
                            .into_iter()
                            .map(|document| FieldValue::Object(document.fields))
                            .collect(),
                    ),
                )]),
            })],
        ))
        .unwrap();

    let records = store.load_records().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].task_id, "task_float_checksum");
}

#[derive(Clone, Copy, Debug)]
enum AdmissionCapacityEntryPoint {
    Insert,
    Upsert,
    ReplicationAdd,
    Delete,
    ReplicationDelete,
    Compact,
}

impl AdmissionCapacityEntryPoint {
    /// TODO: Document AdmissionCapacityEntryPoint.admit.
    fn admit(self, manager: &IndexManager, tenant_id: &str) -> Result<TaskInfo> {
        match self {
            Self::Insert => manager.add_documents_insert(
                tenant_id,
                vec![write_queue_test_document("insert_capacity_doc", "coverage")],
            ),
            Self::Upsert => manager.add_documents(
                tenant_id,
                vec![write_queue_test_document("upsert_capacity_doc", "coverage")],
            ),
            Self::ReplicationAdd => manager.add_documents_for_replication(
                tenant_id,
                vec![write_queue_test_document(
                    "replication_add_capacity_doc",
                    "coverage",
                )],
            ),
            Self::Delete => {
                manager.delete_documents(tenant_id, vec!["delete_capacity_missing_doc".to_string()])
            }
            Self::ReplicationDelete => manager.delete_documents_for_replication(
                tenant_id,
                vec!["replication_delete_capacity_missing_doc".to_string()],
            ),
            Self::Compact => manager.compact_index(tenant_id),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum InvalidEpochAdmission {
    Closed,
    Stale,
}

/// TODO: Document assert_queue_full_preserves_pre_admission_state.
fn assert_queue_full_preserves_pre_admission_state(
    entry_point: AdmissionCapacityEntryPoint,
    temp_dir: &TempDir,
) {
    let tenant_id = "write_queue_capacity_table";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    fill_write_queue_without_admission(&manager, tenant_id);
    let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
    let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);
    let result = entry_point.admit(&manager, tenant_id);
    assert!(
        matches!(result, Err(FlapjackError::QueueFull)),
        "expected QueueFull for {entry_point:?}, got {result:?}"
    );
    let after_keys = tenant_task_key_snapshot(&manager, tenant_id);
    let after_records = tenant_admission_record_count(temp_dir.path(), tenant_id);
    assert!(
        manager.abort_tenant_write_task_for_test(tenant_id),
        "tenant write_queue task should still be abortable after capacity probe"
    );
    let leaked_keys: Vec<_> = after_keys
        .difference(&before_keys)
        .take(4)
        .cloned()
        .collect();
    assert!(
        leaked_keys.is_empty(),
        "{entry_point:?} QueueFull admission failure must not allocate a canonical task id or numeric alias; leaked task keys: {leaked_keys:?}"
    );
    assert_eq!(
        after_records, before_records,
        "{entry_point:?} QueueFull admission failure must leave zero new admission records"
    );
}

fn advance_epoch_after_first_capture(
    base_path: &Path,
    tenant_id: &str,
    target: publication::PublicationTarget,
) -> super::write::WriteAdmissionCheckpointHookGuard {
    let advanced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let base_path = base_path.to_path_buf();
    let tenant_id = tenant_id.to_string();
    IndexManager::set_write_admission_checkpoint_hook_for_test({
        let advanced = std::sync::Arc::clone(&advanced);
        move |checkpoint_tenant, checkpoint| {
            if checkpoint_tenant == tenant_id
                && checkpoint == WriteAdmissionCheckpoint::Captured
                && !advanced.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let fence = publication::compare_and_advance_publication_epoch(
                    &base_path,
                    &target,
                    publication::PublicationEpoch(0),
                )
                .unwrap();
                drop(fence);
            }
        }
    })
}

fn assert_queue_full_wins_over_invalid_epoch(invalid_epoch: InvalidEpochAdmission) {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_full_invalid_epoch";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    fill_write_queue_without_admission(&manager, tenant_id);
    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    let _hook = match invalid_epoch {
        InvalidEpochAdmission::Closed => None,
        InvalidEpochAdmission::Stale => Some(advance_epoch_after_first_capture(
            temp_dir.path(),
            tenant_id,
            target.clone(),
        )),
    };
    let _fence = match invalid_epoch {
        InvalidEpochAdmission::Closed => Some(
            publication::compare_and_advance_publication_epoch(
                temp_dir.path(),
                &target,
                publication::PublicationEpoch(0),
            )
            .unwrap(),
        ),
        InvalidEpochAdmission::Stale => None,
    };
    let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
    let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);

    let result = manager.delete_documents(tenant_id, vec!["full_invalid_epoch_doc".to_string()]);

    assert!(
        matches!(result, Err(FlapjackError::QueueFull)),
        "QueueFull must win over {invalid_epoch:?} epoch rejection when the existing queue is already full, got {result:?}"
    );
    assert_eq!(
        tenant_task_key_snapshot(&manager, tenant_id),
        before_keys,
        "QueueFull precedence failure must not allocate task aliases"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        before_records,
        "QueueFull precedence failure must not append admission records"
    );
    assert!(
        manager.abort_tenant_write_task_for_test(tenant_id),
        "capacity precedence probe must use the existing tenant write_queue"
    );
}

/// Install a live single-slot queue with its only capacity permit occupied.
fn fill_write_queue_without_admission(manager: &IndexManager, tenant_id: &str) {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tx.try_send(WriteOp {
        task_id: "synthetic_capacity_task".to_string(),
        actions: vec![WriteAction::Delete("synthetic_missing_doc".to_string())],
    })
    .expect("single-slot capacity queue should accept the first synthetic write");
    manager.write_queues.insert(
        tenant_id.to_string(),
        super::write::TenantWriteQueue {
            sender: tx,
            index: manager.get_or_load(tenant_id).unwrap(),
        },
    );
    manager.write_task_handles.insert(
        tenant_id.to_string(),
        WriteTaskHandle::new(tokio::spawn(async move {
            let _receiver = rx;
            std::future::pending().await
        })),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_drop_cancels_all_write_workers_before_waiting_for_lock_release() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_ids = [
        "drop_waits_for_writer_lock_release_a".to_string(),
        "drop_waits_for_writer_lock_release_b".to_string(),
    ];
    let manager = IndexManager::new(temp_dir.path());

    for tenant_id in &tenant_ids {
        manager.create_tenant(tenant_id).unwrap();
        manager
            .add_documents_sync(
                tenant_id,
                vec![write_queue_test_document("seed", "seed document")],
            )
            .await
            .unwrap();
    }

    let (first_close_started_tx, first_close_started_rx) = mpsc::channel();
    let (second_close_started_tx, second_close_started_rx) = mpsc::channel();
    let (release_close_tx, release_close_rx) = mpsc::channel();
    let release_close_rx = std::sync::Mutex::new(Some(release_close_rx));
    let close_count = AtomicUsize::new(0);
    let _hook = crate::index::write_queue::set_writer_close_hook_for_test({
        let tenant_ids = tenant_ids.clone();
        move |closing_tenant| {
            if tenant_ids
                .iter()
                .any(|tenant_id| tenant_id == closing_tenant)
            {
                match close_count.fetch_add(1, AtomicOrdering::SeqCst) {
                    0 => {
                        first_close_started_tx
                            .send(closing_tenant.to_string())
                            .unwrap();
                        let receiver = release_close_rx.lock().unwrap().take().unwrap();
                        let _ = receiver.recv();
                    }
                    1 => second_close_started_tx
                        .send(closing_tenant.to_string())
                        .unwrap(),
                    _ => {}
                }
            }
        }
    });

    let (drop_done_tx, drop_done_rx) = mpsc::channel();
    let drop_thread = std::thread::spawn(move || {
        drop(manager);
        drop_done_tx.send(()).unwrap();
    });

    let first_closing_tenant = first_close_started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("drop must cancel the worker and reach the writer-close checkpoint");
    let second_closing_tenant = second_close_started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("drop must cancel every worker before waiting for the first worker to close");
    assert_ne!(first_closing_tenant, second_closing_tenant);
    assert!(
        drop_done_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "IndexManager::drop must wait until the cancelled worker releases its writer lock"
    );

    release_close_tx.send(()).unwrap();
    drop_done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("drop must complete after the worker releases its writer lock");
    drop_thread.join().unwrap();

    let restarted = IndexManager::new(temp_dir.path());
    for tenant_id in &tenant_ids {
        restarted.create_tenant(tenant_id).unwrap();
        restarted
            .add_documents_sync(
                tenant_id,
                vec![write_queue_test_document("after", "after restart")],
            )
            .await
            .expect("restart write must acquire the released Tantivy writer lock");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn fill_write_queue_without_admission_keeps_a_live_channel_at_capacity() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_live_capacity_fixture";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();

    fill_write_queue_without_admission(&manager, tenant_id);

    let queue = manager
        .write_queues
        .get(tenant_id)
        .expect("capacity fixture should install the tenant queue");
    assert_eq!(
        queue.sender.capacity(),
        0,
        "capacity fixture should occupy the channel's only slot"
    );
    assert!(
        !queue.sender.is_closed(),
        "capacity fixture must retain a live receiver so it exercises pressure rather than disconnection"
    );
    drop(queue);
    assert!(manager.abort_tenant_write_task_for_test(tenant_id));
}

struct EpochAdmissionConcurrencyHarness {
    first_validated_rx: std::sync::mpsc::Receiver<()>,
    release_first_tx: std::sync::mpsc::Sender<()>,
    stale_captured_rx: std::sync::mpsc::Receiver<()>,
    release_stale_tx: std::sync::mpsc::Sender<()>,
    admitted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    refused: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _hook: super::write::WriteAdmissionCheckpointHookGuard,
}

impl EpochAdmissionConcurrencyHarness {
    fn new(tenant_id: &'static str) -> Self {
        let (first_validated_tx, first_validated_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
        let release_first_rx = std::sync::Arc::new(std::sync::Mutex::new(release_first_rx));
        let (stale_captured_tx, stale_captured_rx) = std::sync::mpsc::channel();
        let (release_stale_tx, release_stale_rx) = std::sync::mpsc::channel();
        let release_stale_rx = std::sync::Arc::new(std::sync::Mutex::new(release_stale_rx));
        let target_captures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target_validations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let admitted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refused = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = IndexManager::set_write_admission_checkpoint_hook_for_test({
            let release_first_rx = std::sync::Arc::clone(&release_first_rx);
            let release_stale_rx = std::sync::Arc::clone(&release_stale_rx);
            let target_captures = std::sync::Arc::clone(&target_captures);
            let target_validations = std::sync::Arc::clone(&target_validations);
            move |checkpoint_tenant, checkpoint| {
                if checkpoint_tenant != tenant_id {
                    return;
                }
                match checkpoint {
                    WriteAdmissionCheckpoint::Captured => {
                        if target_captures.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                            stale_captured_tx.send(()).unwrap();
                            release_stale_rx.lock().unwrap().recv().unwrap();
                        }
                    }
                    WriteAdmissionCheckpoint::Validated => {
                        if target_validations.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
                        {
                            first_validated_tx.send(()).unwrap();
                            release_first_rx.lock().unwrap().recv().unwrap();
                        }
                    }
                }
            }
        });
        Self {
            first_validated_rx,
            release_first_tx,
            stale_captured_rx,
            release_stale_tx,
            admitted,
            refused,
            _hook: hook,
        }
    }

    fn wait_for_first_validated_guard(&self) {
        self.first_validated_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first admission must pause while holding a validated guard");
    }

    fn wait_for_stale_old_epoch_capture(&self) {
        self.stale_captured_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second admission must pause after capturing the old epoch");
    }

    fn release_first_admission(&self) {
        self.release_first_tx.send(()).unwrap();
    }

    fn release_stale_admission(&self) {
        self.release_stale_tx.send(()).unwrap();
    }

    fn record_admitted(&self) {
        self.admitted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn record_refused(&self) {
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn assert_nonzero_class_counts(&self) {
        assert!(
            self.admitted.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "admitted class denominator must be non-zero"
        );
        assert!(
            self.refused.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "refused class denominator must be non-zero"
        );
    }
}

fn spawn_epoch_advance(
    base_path: PathBuf,
    tenant_id: &'static str,
) -> (
    std::sync::mpsc::Receiver<publication::PublicationEpoch>,
    std::thread::JoinHandle<()>,
) {
    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    let (advance_tx, advance_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let fence = publication::compare_and_advance_publication_epoch(
            &base_path,
            &target,
            publication::PublicationEpoch(0),
        )
        .unwrap();
        let advanced = fence.advanced();
        drop(fence);
        advance_tx.send(advanced).unwrap();
    });
    (advance_rx, handle)
}

/// TODO: Document tenant_tree_bytes.
fn tenant_tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    /// TODO: Document collect.
    fn collect(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let mut entries: Vec<_> = std::fs::read_dir(current)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

/// TODO: Document create_move_fixture.
async fn create_move_fixture(manager: &IndexManager, tenant: &str, marker: &str) {
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(
            tenant,
            vec![Document {
                id: format!("{marker}_document"),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text(format!("{marker} searchable")),
                )]),
            }],
        )
        .await
        .unwrap();
    let path = manager.base_path.join(tenant);
    std::fs::write(
        path.join("settings.json"),
        format!(r#"{{"marker":"{marker}"}}"#),
    )
    .unwrap();
    std::fs::create_dir_all(path.join("oplog")).unwrap();
    std::fs::write(path.join("oplog/move_test.jsonl"), marker).unwrap();
    let version = crate::index::version_store::VersionRecord::new(41, marker, false, 41);
    let version_store = crate::index::version_store::VersionStore::open(&path).unwrap();
    assert!(version_store.upsert("move-object", &version).unwrap());
    drop(
        manager
            .quiesce_tenant(&tenant.to_string())
            .await
            .expect("quiescing the move fixture writer must succeed"),
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(stage_4_manager_quiesce)]
async fn export_and_import_during_active_write_round_trip_exactly() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let source_tenant = "stage4_source_export_quiesce";
    let destination_tenant = "stage4_destination_import_quiesce";
    // Scope the injected commit stall to this test's own source tenant: the
    // FLAPJACK_WRITE_QUEUE_TEST_COMMIT_DELAY_MS env var would stall every write queue in the
    // shared lib-test process and fail unrelated tests running in parallel.
    let _source_commit_delay = crate::index::write_queue::delay_commits_for_test(
        source_tenant,
        Duration::from_millis(250),
    );
    manager.create_tenant(source_tenant).unwrap();
    manager.create_tenant(destination_tenant).unwrap();
    manager
        .add_documents_sync(
            source_tenant,
            vec![
                write_queue_test_document("source_one", "source first"),
                write_queue_test_document("source_two", "source second"),
            ],
        )
        .await
        .unwrap();
    manager
        .add_documents_sync(
            destination_tenant,
            vec![write_queue_test_document(
                "stale_destination",
                "stale cached",
            )],
        )
        .await
        .unwrap();
    let source_version =
        crate::index::version_store::VersionRecord::new(301, "source-node", false, 3);
    {
        let source_store =
            crate::index::version_store::VersionStore::open(&temp_dir.path().join(source_tenant))
                .unwrap();
        assert!(source_store
            .upsert("source-version", &source_version)
            .unwrap());
        let destination_store = crate::index::version_store::VersionStore::open(
            &temp_dir.path().join(destination_tenant),
        )
        .unwrap();
        assert!(destination_store
            .upsert(
                "stale-version",
                &crate::index::version_store::VersionRecord::new(99, "destination-node", true, 1,),
            )
            .unwrap());
    }
    assert_document_title(
        &manager,
        destination_tenant,
        "stale_destination",
        "stale cached",
    );

    let active_source_task = manager
        .add_documents(
            source_tenant,
            vec![write_queue_test_document("source_three", "source third")],
        )
        .unwrap();
    wait_for_task_processing(&manager, &active_source_task.id).await;

    let export_path = temp_dir.path().join("source_export");
    let source_merge_wait_before = retained_channel_closed_count(source_tenant);
    manager
        .export_tenant_wait(&source_tenant.to_string(), export_path.clone())
        .await
        .unwrap();
    assert_retained_channel_closed_delta(
        source_tenant,
        source_merge_wait_before,
        "export_tenant_wait must close the source writer through merge quiescence before reading files",
    );
    assert_quiescence_before_publication(source_tenant, "manager_export_publication");

    let destination_merge_wait_before = retained_channel_closed_count(destination_tenant);
    manager
        .import_tenant(&destination_tenant.to_string(), &export_path)
        .await
        .unwrap();
    assert_retained_channel_closed_delta(
        destination_tenant,
        destination_merge_wait_before,
        "import_tenant must close the destination writer through merge quiescence before replacing files"
    );
    assert_quiescence_before_publication(destination_tenant, "manager_import_publication");
    manager
        .wait_for_write_durable(&active_source_task.id)
        .await
        .unwrap();

    assert_tenant_titles(
        &manager,
        destination_tenant,
        &[
            ("source_one", "source first"),
            ("source_two", "source second"),
            ("source_three", "source third"),
        ],
    );
    assert!(
        manager
            .get_document(destination_tenant, "stale_destination")
            .unwrap()
            .is_none(),
        "import must reload/replace the cached destination generation exactly"
    );
    let imported_store =
        crate::index::version_store::VersionStore::open(&temp_dir.path().join(destination_tenant))
            .unwrap();
    assert_eq!(
        imported_store.get("source-version").unwrap(),
        Some(source_version)
    );
    assert_eq!(imported_store.get("stale-version").unwrap(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn import_tenant_preserves_existing_destination_when_source_copy_fails() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "import_copy_failure_preserves_destination";
    manager.create_tenant(tenant_id).unwrap();
    manager
        .add_documents_sync(
            tenant_id,
            vec![write_queue_test_document(
                "existing",
                "existing destination",
            )],
        )
        .await
        .unwrap();
    let tenant_path = temp_dir.path().join(tenant_id);
    // Close the persistent writer before snapshotting the destination tree.
    // While a writer is live it rewrites its runtime backpressure-state file
    // (`write_backpressure_pause.json`) in the background, which mutates the tree
    // between the two snapshots and flakes this byte-for-byte comparison under
    // parallel load. A failed import must neither reopen the writer nor touch the
    // tree, so the quiesced snapshot is the correct stable baseline.
    drop(
        manager
            .quiesce_tenant(&tenant_id.to_string())
            .await
            .expect("quiescing the destination writer must succeed"),
    );
    let before = tenant_tree_bytes(&tenant_path);
    let missing_source = temp_dir.path().join("missing_import_source");

    manager
        .import_tenant(&tenant_id.to_string(), &missing_source)
        .await
        .expect_err("a missing import source must fail");

    assert_eq!(
        tenant_tree_bytes(&tenant_path),
        before,
        "a staging failure must leave the prior destination generation byte-for-byte intact"
    );
    assert_document_title(&manager, tenant_id, "existing", "existing destination");
}

#[tokio::test(flavor = "current_thread")]
async fn import_tenant_staging_does_not_block_the_async_runtime() {
    let temp_dir = TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(temp_dir.path()));
    let tenant_id = "import_staging_runtime_isolation";
    let source = temp_dir.path().join("import_staging_source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("marker"), "staged").unwrap();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_tenant = tenant_id.to_string();
    let _hook = IndexManager::set_import_staging_proof_hook_for_test({
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        let waiting = Arc::clone(&waiting);
        move |observed_tenant| {
            if observed_tenant != hook_tenant {
                return;
            }
            waiting.store(true, std::sync::atomic::Ordering::SeqCst);
            entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20));
            waiting.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let started_at = Instant::now();
    let import_manager = Arc::clone(&manager);
    let import_tenant = tenant_id.to_string();
    let import_task =
        tokio::spawn(async move { import_manager.import_tenant(&import_tenant, &source).await });

    tokio::time::timeout(Duration::from_secs(20), entered_rx)
        .await
        .unwrap()
        .expect("blocking-pool import staging should reach the proof hook");
    assert!(
        waiting.load(std::sync::atomic::Ordering::SeqCst),
        "current-thread runtime must observe staging while its blocking hook is still held"
    );
    eprintln!(
        "import staging reached with runtime responsive: {:.6}s",
        started_at.elapsed().as_secs_f64()
    );
    release_tx.send(()).unwrap();
    import_task.await.unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(temp_dir.path().join(tenant_id).join("marker")).unwrap(),
        "staged"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_preserves_directory_when_quiesce_fails() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "delete_quiesce_failure";

    manager.create_tenant(tenant_id).unwrap();
    let analytics_config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(analytics_config.clone());
    manager.set_analytics_collector(collector);
    let analytics_marker = analytics_config
        .searches_dir(tenant_id)
        .join("retained.parquet");
    std::fs::create_dir_all(analytics_marker.parent().unwrap()).unwrap();
    std::fs::write(&analytics_marker, b"retained analytics").unwrap();
    if let Some((_, handle)) = manager.write_task_handles.remove(tenant_id) {
        handle.abort();
    }
    manager.write_task_handles.insert(
        tenant_id.to_string(),
        WriteTaskHandle::new(tokio::spawn(async {
            Err(FlapjackError::Tantivy(
                "injected delete drain failure".to_string(),
            ))
        })),
    );

    let error = manager
        .delete_tenant(&tenant_id.to_string())
        .await
        .expect_err("delete must abort before directory removal when quiesce fails");

    assert!(
        error.to_string().contains("injected delete drain failure"),
        "delete must propagate the quiesce failure, got {error}"
    );
    assert!(
        temp_dir.path().join(tenant_id).is_dir(),
        "failed quiesce must leave the tenant directory intact"
    );
    assert!(
        analytics_marker.exists(),
        "failed quiesce must not erase analytics for a tenant that remains live"
    );
    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    assert!(!publication::analytics_purge_is_pending(temp_dir.path(), &target).unwrap());
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_absent_tenant_does_not_leave_publication_fence_residue() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "absent_delete_target";

    let error = manager
        .delete_tenant(&tenant_id.to_string())
        .await
        .expect_err("deleting an absent tenant must report TenantNotFound");
    assert!(matches!(error, FlapjackError::TenantNotFound(_)));

    let epoch_paths =
        publication::publication_epoch_paths_for_target_path(&temp_dir.path().join(tenant_id));
    assert!(
        !epoch_paths.lock.exists(),
        "an absent delete must not leave an epoch lock that poisons later publication repair"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(publication_epoch_open_lock_file_checkpoint_hook)]
async fn analytics_delete_target_fence_pauses_concurrent_create_until_absence_commits() {
    let temp_dir = TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(temp_dir.path()));
    let tenant_id = "analytics_delete_create_race".to_string();
    let analytics_config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    manager.set_analytics_collector(AnalyticsCollector::new(analytics_config.clone()));
    std::fs::create_dir_all(
        analytics_config
            .target_artifact_paths(&tenant_id)
            .searches_dir,
    )
    .unwrap();
    let expected_lock_path = temp_dir
        .path()
        .join(".publication/analytics_delete_create_race/epoch.lock");
    let first_matching_open = Arc::new(AtomicBool::new(true));
    let (delete_entered_tx, delete_entered_rx) = mpsc::channel();
    let (release_delete_tx, release_delete_rx) = mpsc::channel();
    let release_delete_rx = std::sync::Mutex::new(release_delete_rx);
    let _hook = publication::set_publication_epoch_open_lock_file_checkpoint_hook_for_test({
        let first_matching_open = Arc::clone(&first_matching_open);
        move |lock_path| {
            if lock_path == expected_lock_path
                && first_matching_open.swap(false, AtomicOrdering::SeqCst)
            {
                delete_entered_tx.send(()).unwrap();
                release_delete_rx.lock().unwrap().recv().unwrap();
            }
        }
    });

    let delete_manager = Arc::clone(&manager);
    let delete_tenant = tenant_id.clone();
    let delete_thread = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(delete_manager.delete_tenant(&delete_tenant))
    });
    delete_entered_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("absent delete must pause before acquiring its target fence");

    let create_error = manager
        .create_tenant(&tenant_id)
        .expect_err("target fence admission must pause a concurrent create");
    assert!(
        matches!(&create_error, FlapjackError::IndexPaused(_)),
        "the concurrent create must observe the real pending target fence, got {create_error}"
    );
    assert!(!matches!(&create_error, FlapjackError::TenantNotFound(_)));
    release_delete_tx.send(()).unwrap();
    let error = delete_thread
        .join()
        .unwrap()
        .expect_err("the exclusively fenced absent delete must report not-found");

    assert!(matches!(error, FlapjackError::TenantNotFound(_)));
    assert!(!temp_dir.path().join(&tenant_id).exists());
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_does_not_report_not_found_when_target_fence_fails() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "analytics_delete_fence_failure".to_string();
    std::fs::create_dir_all(
        temp_dir
            .path()
            .join(".publication/analytics_delete_fence_failure/epoch.lock"),
    )
    .unwrap();

    let error = manager
        .delete_tenant(&tenant_id)
        .await
        .expect_err("invalid target fence must fail closed");

    assert!(!matches!(error, FlapjackError::TenantNotFound(_)));
    assert!(error.to_string().contains("target fence failed"));
}

#[test]
fn analytics_delete_rejects_marker_with_mismatched_target_identity() {
    let temp_dir = TempDir::new().unwrap();
    let target = publication::PublicationTarget::new("marker-target").unwrap();
    publication::mark_analytics_purge_pending(temp_dir.path(), &target).unwrap();
    let marker_path = temp_dir
        .path()
        .join(".publication/marker-target/analytics-purge-pending.json");
    std::fs::write(
        marker_path,
        br#"{"schemaVersion":1,"target":"different-target"}"#,
    )
    .unwrap();

    let error = publication::analytics_purge_is_pending(temp_dir.path(), &target)
        .expect_err("marker identity mismatch must fail closed");
    assert!(error.to_string().contains("identity"));
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_treats_an_absent_analytics_root_as_already_clean() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "analytics_root_never_created";
    let analytics_config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    manager.set_analytics_collector(AnalyticsCollector::new(analytics_config.clone()));
    manager.create_tenant(tenant_id).unwrap();
    assert!(
        !analytics_config.data_dir.exists(),
        "the regression requires analytics to have never created its root"
    );

    manager
        .delete_tenant(&tenant_id.to_string())
        .await
        .expect("an absent analytics root is already clean");

    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    assert!(!temp_dir.path().join(tenant_id).exists());
    assert!(!publication::analytics_purge_is_pending(temp_dir.path(), &target).unwrap());
    assert!(!analytics_config
        .index_deletion_quarantine_path(tenant_id)
        .exists());
    assert!(
        !analytics_config.data_dir.exists(),
        "cleanup must not create an empty analytics namespace"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_survives_quarantine_erase_failure_and_startup_finishes_it() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "analytics_orphan_retry";
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant(name).unwrap();
    let analytics = config.target_artifact_paths(name).index_root;
    std::fs::create_dir_all(analytics.join("searches")).unwrap();
    std::fs::write(analytics.join("searches/customer.parquet"), b"old").unwrap();
    let (failed, failure) = mpsc::channel();
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
        if tenant == name && phase == "delete-cleanup-failed" {
            failed.send(()).unwrap();
        }
    }));
    collector.fail_next_quarantine_remove_for_test();
    manager.delete_tenant(&name.to_owned()).await.unwrap();
    failure.recv_timeout(Duration::from_secs(10)).unwrap();
    let retired = std::fs::read_dir(root.path().join(".retired_indexes"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let quarantine = std::fs::read_dir(config.retired_index_deletions_dir())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        quarantine.join("searches/customer.parquet").exists(),
        "injected failure retains old data only in its per-deletion folder"
    );
    assert!(!analytics.exists());
    assert!(!publication::analytics_purge_is_pending(
        root.path(),
        &publication::PublicationTarget::new(name).unwrap()
    )
    .unwrap());
    manager.create_tenant(name).unwrap();
    manager
        .add_documents_sync(
            name,
            vec![Document::from_json(&serde_json::json!({"objectID":"new"})).unwrap()],
        )
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    drop(_hook);
    drop(manager);
    let restored = IndexManager::new(root.path());
    restored.set_analytics_collector(AnalyticsCollector::new(config));
    restored.repair_publications_before_serve().unwrap();
    assert!(!retired.exists());
    assert!(
        !quarantine.exists(),
        "startup must erase the per-deletion folder"
    );
    assert!(restored.get_document(name, "new").unwrap().is_some());
    restored.graceful_shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_failed_tenant_removal_restores_staged_data_and_admission() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "analytics_delete_rollback";
    let analytics_config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(analytics_config.clone());
    manager.set_analytics_collector(collector);
    manager.create_tenant(tenant_id).unwrap();
    let customer_data = analytics_config
        .searches_dir(tenant_id)
        .join("customer.parquet");
    std::fs::create_dir_all(customer_data.parent().unwrap()).unwrap();
    std::fs::write(&customer_data, b"customer").unwrap();
    manager.fail_next_tenant_removal_for_test();

    manager
        .delete_tenant(&tenant_id.to_string())
        .await
        .expect_err("injected physical deletion failure");

    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    assert!(temp_dir.path().join(tenant_id).exists());
    assert!(
        customer_data.exists(),
        "rollback must restore exact analytics"
    );
    assert!(!analytics_config
        .index_deletion_quarantine_path(tenant_id)
        .exists());
    assert!(!publication::analytics_purge_is_pending(temp_dir.path(), &target).unwrap());
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_targeted_repair_restores_staged_data_when_removal_never_committed() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "analytics_delete_precommit_crash";
    let analytics_config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(analytics_config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant(tenant_id).unwrap();
    let analytics_root = analytics_config.target_artifact_paths(tenant_id).index_root;
    std::fs::create_dir_all(analytics_root.join("searches")).unwrap();
    let customer_data = analytics_root.join("searches/customer.parquet");
    std::fs::write(&customer_data, b"customer").unwrap();

    let target = publication::PublicationTarget::new(tenant_id).unwrap();
    let quarantine = analytics_config.index_deletion_quarantine_path(tenant_id);
    publication::mark_analytics_purge_pending(temp_dir.path(), &target).unwrap();
    collector
        .stage_index_deletion(tenant_id, &quarantine)
        .unwrap();
    assert!(temp_dir.path().join(tenant_id).exists());
    assert!(quarantine.exists());

    manager.repair_publication_target(tenant_id).unwrap();

    assert!(
        customer_data.exists(),
        "targeted repair must restore precommit analytics"
    );
    assert!(!quarantine.exists());
    assert!(!publication::analytics_purge_is_pending(temp_dir.path(), &target).unwrap());
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(stage_4_manager_quiesce)]
async fn index_deletion_and_replacement_quiesce_the_persistent_writer() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let budget = Arc::clone(&manager.writer_budget);
    let delete_target = "stage4_delete_target_quiesce";
    let replace_target = "stage4_replace_target_quiesce";
    let replace_source = "stage4_replace_source_quiesce";

    manager.create_tenant(delete_target).unwrap();
    manager
        .add_documents_sync(
            delete_target,
            vec![write_queue_test_document("delete_seed", "delete seed")],
        )
        .await
        .unwrap();
    let delete_merge_wait_before = retained_channel_closed_count(delete_target);

    manager
        .delete_tenant(&delete_target.to_string())
        .await
        .unwrap();

    assert_retained_channel_closed_delta(
        delete_target,
        delete_merge_wait_before,
        "delete_tenant must close the persistent writer through merge quiescence",
    );
    assert_quiescence_before_publication(delete_target, "manager_delete_publication");
    assert!(
        !temp_dir.path().join(delete_target).exists(),
        "delete_tenant must remove the destination tree"
    );

    for tenant_offset in 0..=budget.max_concurrent_writers() {
        let tenant_id = format!("stage4_delete_readmit_{tenant_offset}");
        manager.create_tenant(&tenant_id).unwrap();
        manager
            .add_documents_sync(
                &tenant_id,
                vec![write_queue_test_document(
                    &format!("delete_readmit_doc_{tenant_offset}"),
                    "readmission after delete",
                )],
            )
            .await
            .unwrap();
        manager.delete_tenant(&tenant_id).await.unwrap();
    }

    manager.create_tenant(replace_target).unwrap();
    manager.create_tenant(replace_source).unwrap();
    manager
        .add_documents_sync(
            replace_target,
            vec![write_queue_test_document(
                "old_generation",
                "old generation",
            )],
        )
        .await
        .unwrap();
    manager
        .add_documents_sync(
            replace_source,
            vec![write_queue_test_document(
                "new_generation",
                "new generation",
            )],
        )
        .await
        .unwrap();
    let destination_version =
        crate::index::version_store::VersionRecord::new(401, "shared-node", true, 17)
            .with_origin_proof(41, [0x41; 32]);
    let source_version =
        crate::index::version_store::VersionRecord::new(401, "shared-node", true, 2)
            .with_origin_proof(41, [0x41; 32]);
    let source_only_version =
        crate::index::version_store::VersionRecord::new(302, "source-node", true, 2)
            .with_origin_proof(30, [0x30; 32]);
    let destination_older_version =
        crate::index::version_store::VersionRecord::new(450, "source-wins", false, 55)
            .with_origin_proof(45, [0x45; 32]);
    let source_newer_version =
        crate::index::version_store::VersionRecord::new(451, "source-wins", true, 2)
            .with_origin_proof(46, [0x46; 32]);
    {
        let destination_store =
            crate::index::version_store::VersionStore::open(&temp_dir.path().join(replace_target))
                .unwrap();
        assert!(destination_store
            .upsert("replacement-version", &destination_version)
            .unwrap());
        assert!(destination_store
            .upsert("source-newer-version", &destination_older_version)
            .unwrap());
        let source_store =
            crate::index::version_store::VersionStore::open(&temp_dir.path().join(replace_source))
                .unwrap();
        assert!(source_store
            .upsert("replacement-version", &source_version)
            .unwrap());
        assert!(source_store
            .upsert("source-newer-version", &source_newer_version)
            .unwrap());
        assert!(source_store
            .upsert("source-only-version", &source_only_version)
            .unwrap());
    }
    let erased_version = manager
        .get_object_version(replace_target, "old_generation")
        .unwrap()
        .unwrap();
    let replacement_merge_wait_before = retained_channel_closed_count(replace_target);
    let old_destination_files = tenant_managed_files(&manager, replace_target);
    assert!(
        !old_destination_files.is_empty(),
        "replacement fixture must create destination segment files before publication"
    );
    let staging_baseline = manager
        .capture_replacement_staging_baseline(replace_target)
        .await
        .unwrap();
    let publication = publication::PreStagedPublication::prepare(
        temp_dir.path(),
        publication::PublicationTarget::new(replace_target).unwrap(),
    )
    .unwrap();
    let snapshot_bytes =
        crate::index::snapshot::export_to_bytes(&temp_dir.path().join(replace_source)).unwrap();
    crate::index::snapshot::import_from_bytes(&snapshot_bytes, &publication.paths().staging)
        .unwrap();

    manager
        .replace_index_contents_from_pre_staged(publication, replace_target, staging_baseline)
        .await
        .unwrap();

    assert_retained_channel_closed_delta(
        replace_target,
        replacement_merge_wait_before,
        "replacement must drain and merge-quiesce the destination writer",
    );
    assert_quiescence_before_publication(replace_target, "manager_replace_publication");
    assert_document_title(&manager, replace_target, "new_generation", "new generation");
    assert!(
        manager
            .get_document(replace_target, "old_generation")
            .unwrap()
            .is_none(),
        "replacement must remove destination generation documents"
    );
    assert_no_stale_destination_root_files(
        &temp_dir.path().join(replace_target),
        &old_destination_files,
    );
    let promoted_store =
        crate::index::version_store::VersionStore::open(&temp_dir.path().join(replace_target))
            .unwrap();
    let promoted_watermark = std::fs::read_to_string(
        temp_dir
            .path()
            .join(replace_target)
            .join(crate::index::oplog::COMMITTED_SEQ_FILE),
    )
    .unwrap()
    .parse::<u64>()
    .unwrap();
    let cut_row = manager
        .get_or_create_oplog_result(replace_target)
        .unwrap()
        .read_retained_row(staging_baseline.value())
        .unwrap()
        .unwrap();
    for (id, previous) in [
        ("replacement-version", &destination_version),
        ("source-newer-version", &destination_older_version),
    ] {
        let expected = crate::index::version_store::VersionRecord::new(
            cut_row.timestamp_ms,
            cut_row.node_id.clone(),
            true,
            staging_baseline.value(),
        )
        .with_origin_proof(
            crate::index::oplog::replication_origin_seq(&cut_row.payload)
                .unwrap()
                .unwrap_or(cut_row.seq),
            crate::index::oplog::delete_effect_digest(id),
        );
        assert_eq!(
            promoted_store.get(id).unwrap(),
            Some(expected.clone()),
            "native cut floor: {id}"
        );
        assert_eq!(
            previous.compare_replication_proof(&expected),
            crate::index::version_store::VersionProofComparison::Older,
            "pre-cut native retry: {id}"
        );
    }
    assert_eq!(
        promoted_store.get("source-only-version").unwrap(),
        Some(
            crate::index::version_store::VersionRecord::new(
                source_only_version.timestamp_ms,
                source_only_version.node_id.clone(),
                source_only_version.tombstone,
                staging_baseline.value(),
            )
            .with_origin_proof(
                source_only_version.origin_seq.unwrap(),
                source_only_version.effect_digest.unwrap(),
            )
        ),
        "replacement must preserve staged-only rows with a destination-local sequence"
    );
    assert!(promoted_watermark >= staging_baseline.value());
    let removed = promoted_store.get("old_generation").unwrap().unwrap();
    assert_eq!(
        removed,
        crate::index::version_store::VersionRecord::new(
            cut_row.timestamp_ms,
            cut_row.node_id.clone(),
            true,
            staging_baseline.value()
        )
        .with_origin_proof(
            crate::index::oplog::replication_origin_seq(&cut_row.payload)
                .unwrap()
                .unwrap_or(cut_row.seq),
            erased_version.effect_digest.unwrap()
        ),
        "the cut is the erased write itself, so retain its exact source fingerprint"
    );
    assert_eq!(
        erased_version.compare_replication_proof(&removed),
        crate::index::version_store::VersionProofComparison::Older,
        "redelivery of the replaced-away body is already applied"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(stage_4_manager_quiesce)]
async fn olr_replacement_legacy_null_requires_exact_retained_oplog() {
    fn persist_raw_legacy(
        tenant_path: &Path,
        object_id: &str,
        receipt: &crate::index::oplog::OpLogReceipt,
        oplog_seq: u64,
        partial_origin: bool,
    ) {
        let connection = rusqlite::Connection::open(
            crate::index::version_store::VersionStore::database_path(tenant_path),
        )
        .unwrap();
        let origin_seq = partial_origin.then(|| receipt.origin_seq.unwrap().to_be_bytes());
        assert_eq!(
            connection
                .execute(
                    "UPDATE object_versions SET
                        timestamp_ms = ?1,
                        node_id = ?2,
                        tombstone = ?3,
                        oplog_seq = ?4,
                        origin_seq = ?5,
                        effect_digest = NULL
                     WHERE object_id = ?6",
                    rusqlite::params![
                        receipt.timestamp_ms.to_be_bytes().as_slice(),
                        receipt.node_id,
                        receipt.is_tombstone,
                        oplog_seq.to_be_bytes().as_slice(),
                        origin_seq.as_ref().map(|value| value.as_slice()),
                        object_id,
                    ],
                )
                .unwrap(),
            1,
            "the fixture must rewrite one real persisted row to the legacy schema shape"
        );
    }

    for case in [
        "exact",
        "missing",
        "mismatch",
        "partial",
        "duplicate",
        "atomic",
    ] {
        let temp_dir = TempDir::new().unwrap();
        let manager = IndexManager::new_with_node_id(temp_dir.path(), "destination-node");
        let destination = format!("olr_legacy_destination_{case}");
        let staging = format!("olr_legacy_staging_{case}");
        manager.create_tenant(&destination).unwrap();
        manager.create_tenant(&staging).unwrap();
        let exact_document = write_queue_test_document("shared-doc", "exact retained effect");
        manager
            .add_documents_sync(&destination, vec![exact_document.clone()])
            .await
            .unwrap();
        manager
            .add_documents_sync(&staging, vec![exact_document.clone()])
            .await
            .unwrap();
        manager
            .add_documents_sync(
                &destination,
                vec![write_queue_test_document(
                    "destination-sentinel",
                    "must survive a refused publication",
                )],
            )
            .await
            .unwrap();

        let baseline = manager
            .capture_replacement_staging_baseline(&destination)
            .await
            .unwrap();

        let origin = crate::index::oplog::OpLogOrigin::new(9_000_000_000_000, "source-node")
            .with_origin_seq(77);
        let atomic_document = (case == "atomic")
            .then(|| write_queue_test_document("atomic-doc", "atomic retained proof"));
        if let Some(atomic_document) = &atomic_document {
            manager
                .add_documents_sync(&staging, vec![atomic_document.clone()])
                .await
                .unwrap();
        }
        let destination_receipt = manager
            .get_oplog(&destination)
            .unwrap()
            .append_operations_for_task(
                "olr-destination-proof",
                vec![crate::index::oplog::OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({
                        "objectID": "shared-doc",
                        "body": exact_document.to_json()
                    }),
                    origin.clone(),
                )],
            )
            .unwrap()
            .remove(0);
        let staging_oplog = crate::index::oplog::OpLog::open(
            &temp_dir
                .path()
                .join(&staging)
                .join(crate::index::oplog::OPLOG_DIR),
            "logical-source-before-relocation",
            "staging-local",
        )
        .unwrap();
        for ordinal in 0..4 {
            staging_oplog
                .append(
                    "settings",
                    serde_json::json!({"ordinal": ordinal}),
                    crate::index::oplog::AppendDurability::Synced,
                )
                .unwrap();
        }
        let staging_receipt = staging_oplog
            .append_operations_for_task(
                "olr-staging-proof",
                vec![crate::index::oplog::OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({
                        "objectID": "shared-doc",
                        "body": exact_document.to_json()
                    }),
                    origin.clone(),
                )],
            )
            .unwrap()
            .remove(0);
        let atomic_receipt = atomic_document.as_ref().map(|atomic_document| {
            staging_oplog
                .append_operations_for_task(
                    "olr-staging-atomic-proof",
                    vec![crate::index::oplog::OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": "atomic-doc",
                            "body": atomic_document.to_json()
                        }),
                        origin,
                    )],
                )
                .unwrap()
                .remove(0)
        });
        crate::index::oplog::write_committed_seq(
            &temp_dir.path().join(&destination),
            manager.get_oplog(&destination).unwrap().current_seq(),
        )
        .unwrap();
        crate::index::oplog::write_committed_seq(
            &temp_dir.path().join(&staging),
            staging_oplog.current_seq(),
        )
        .unwrap();
        assert!(
            staging_receipt.seq > destination_receipt.seq,
            "the relocated staged sequence domain must exceed destination W"
        );
        assert!(
            baseline.value() < destination_receipt.seq,
            "replacement must replay a non-empty destination delta"
        );
        let staged_legacy_oplog_seq = if case == "missing" {
            staging_receipt.seq + 10_000
        } else {
            staging_receipt.seq
        };
        let destination_store =
            crate::index::version_store::VersionStore::open(&temp_dir.path().join(&destination))
                .unwrap();
        destination_store
            .apply_receipts(std::slice::from_ref(&destination_receipt))
            .unwrap();
        let destination_only_legacy = crate::index::version_store::VersionRecord::new(
            7_777,
            "legacy-destination-node",
            false,
            77_777,
        );
        assert!(destination_store
            .upsert("destination-only-legacy", &destination_only_legacy)
            .unwrap());
        drop(destination_store);
        persist_raw_legacy(
            &temp_dir.path().join(&staging),
            "shared-doc",
            &staging_receipt,
            staged_legacy_oplog_seq,
            case == "partial",
        );
        if case == "mismatch" {
            let connection = rusqlite::Connection::open(
                crate::index::version_store::VersionStore::database_path(
                    &temp_dir.path().join(&staging),
                ),
            )
            .unwrap();
            connection
                .execute(
                    "UPDATE object_versions SET node_id = 'wrong-source-node' WHERE object_id = 'shared-doc'",
                    [],
                )
                .unwrap();
        }
        if let Some(atomic_receipt) = &atomic_receipt {
            persist_raw_legacy(
                &temp_dir.path().join(&staging),
                "atomic-doc",
                atomic_receipt,
                atomic_receipt.seq + 10_000,
                false,
            );
        }
        if case == "duplicate" {
            let segment = std::fs::read_dir(
                temp_dir
                    .path()
                    .join(&staging)
                    .join(crate::index::oplog::OPLOG_DIR),
            )
            .unwrap()
            .filter_map(std::result::Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().starts_with("segment_"))
            .unwrap()
            .path();
            let contents = std::fs::read_to_string(&segment).unwrap();
            let duplicate = contents
                .lines()
                .find(|line| {
                    serde_json::from_str::<crate::index::oplog::OpLogEntry>(line)
                        .is_ok_and(|entry| entry.seq == staging_receipt.seq)
                })
                .unwrap();
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(segment)
                .unwrap();
            std::io::Write::write_all(&mut file, format!("{duplicate}\n").as_bytes()).unwrap();
            std::io::Write::flush(&mut file).unwrap();
        }

        let result = manager
            .replace_index_contents(&staging, &destination, baseline)
            .await;

        if case == "exact" {
            result.expect("matching retained oplog effects must prove an exact legacy merge");
            assert_document_title(
                &manager,
                &destination,
                "shared-doc",
                "exact retained effect",
            );
            let promoted_store = crate::index::version_store::VersionStore::open(
                &temp_dir.path().join(&destination),
            )
            .unwrap();
            let promoted_staged = promoted_store.get("shared-doc").unwrap().unwrap();
            assert_eq!(promoted_staged.origin_seq, staging_receipt.origin_seq);
            assert_eq!(promoted_staged.effect_digest, staging_receipt.effect_digest);
            let cut_row = manager
                .get_oplog(&destination)
                .unwrap()
                .read_retained_row(baseline.value())
                .unwrap()
                .unwrap();
            assert!(cut_row.timestamp_ms > destination_only_legacy.timestamp_ms);
            assert_eq!(
                promoted_store.get("destination-only-legacy").unwrap(),
                Some(
                    crate::index::version_store::VersionRecord::new(
                        cut_row.timestamp_ms,
                        cut_row.node_id.clone(),
                        true,
                        baseline.value(),
                    )
                    .with_origin_proof(
                        crate::index::oplog::replication_origin_seq(&cut_row.payload)
                            .unwrap()
                            .unwrap_or(cut_row.seq),
                        crate::index::oplog::delete_effect_digest("destination-only-legacy"),
                    )
                ),
                "replacement removes the destination-only legacy row; its deletion is proven by the opening cut, not invented old-row evidence"
            );
            assert!(manager
                .get_document(&destination, "destination-only-legacy")
                .unwrap()
                .is_none());
        } else {
            let error = result.expect_err(
                "missing or mismatched retained oplog evidence must refuse replacement",
            );
            assert!(
                error.to_string().contains("proof") || error.to_string().contains("ambiguous"),
                "{case} must fail with explicit retained-proof context: {error}"
            );
            assert_document_title(
                &manager,
                &destination,
                "destination-sentinel",
                "must survive a refused publication",
            );
            if case == "atomic" {
                let staged_store = crate::index::version_store::VersionStore::open(
                    &temp_dir.path().join(&staging),
                )
                .unwrap();
                assert_eq!(
                    staged_store.get("shared-doc").unwrap().unwrap().origin_seq,
                    None,
                    "one bad row must roll back every staged legacy proof update"
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn analytics_delete_purges_exact_data_and_preserves_publication_epoch_fence() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: temp_dir.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant("delete-analytics").unwrap();
    manager.create_tenant("keep-analytics").unwrap();

    let event = |index_name: &str, query_id: &str| SearchEvent {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        query: "query".to_string(),
        query_id: Some(query_id.to_string()),
        index_name: index_name.to_string(),
        nb_hits: 1,
        processing_time_ms: 1,
        user_token: Some("user-1".to_string()),
        user_ip: None,
        filters: None,
        facets: None,
        analytics_tags: None,
        page: 0,
        hits_per_page: 20,
        has_results: true,
        country: None,
        region: None,
        experiment_id: None,
        variant_id: None,
        assignment_method: None,
    };
    collector.record_search(event("delete-analytics", "delete-flushed"));
    collector.record_search(event("keep-analytics", "keep-flushed"));
    collector.flush_all();
    collector.record_search(event("delete-analytics", "delete-buffered"));

    manager
        .delete_tenant(&"delete-analytics".to_string())
        .await
        .unwrap();
    collector.flush_all();

    assert!(!config
        .target_artifact_paths("delete-analytics")
        .index_root
        .exists());
    assert!(config
        .target_artifact_paths("keep-analytics")
        .index_root
        .exists());
    let epoch_paths = publication::publication_epoch_paths_for_target_path(
        &temp_dir.path().join("delete-analytics"),
    );
    assert!(
        epoch_paths.epoch.exists(),
        "delete must retain the ABA epoch"
    );
    assert!(
        epoch_paths.lock.exists(),
        "delete must retain the ABA epoch lock"
    );
}

/// TODO: Document move_index_replaces_destination_and_preserves_complete_source_tree.
#[tokio::test]
async fn move_index_replaces_destination_and_preserves_complete_source_tree() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    create_move_fixture(&manager, "source", "source_marker").await;
    create_move_fixture(&manager, "destination", "old_destination_marker").await;
    let expected_source = tenant_tree_bytes(&temp_dir.path().join("source"));
    let expected_committed_seq =
        std::fs::read_to_string(temp_dir.path().join("source/committed_seq")).unwrap();

    let task = manager.move_index("source", "destination").await.unwrap();

    assert!(!temp_dir.path().join("source").exists());
    assert_eq!(
        tenant_tree_bytes(&temp_dir.path().join("destination")),
        expected_source
    );
    assert_eq!(
        std::fs::read_to_string(temp_dir.path().join("destination/settings.json")).unwrap(),
        r#"{"marker":"source_marker"}"#
    );
    assert_eq!(
        std::fs::read_to_string(temp_dir.path().join("destination/oplog/move_test.jsonl")).unwrap(),
        "source_marker"
    );
    assert_eq!(
        std::fs::read_to_string(temp_dir.path().join("destination/committed_seq")).unwrap(),
        expected_committed_seq
    );
    let moved_store =
        crate::index::version_store::VersionStore::open(&temp_dir.path().join("destination"))
            .unwrap();
    assert_eq!(
        moved_store.get("move-object").unwrap(),
        Some(crate::index::version_store::VersionRecord::new(
            41,
            "source_marker",
            false,
            41,
        ))
    );
    let search = manager
        .search("destination", "source", None, None, 10)
        .unwrap();
    assert_eq!(search.total, 1);
    assert_eq!(search.documents[0].document.id, "source_marker_document");
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id
    );
}

/// TODO: Document move_index_creates_destination_when_none_existed.
#[tokio::test]
async fn move_index_creates_destination_when_none_existed() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    create_move_fixture(&manager, "source", "only_source_marker").await;
    let expected_source = tenant_tree_bytes(&temp_dir.path().join("source"));

    let task = manager.move_index("source", "destination").await.unwrap();

    assert!(!temp_dir.path().join("source").exists());
    assert_eq!(
        tenant_tree_bytes(&temp_dir.path().join("destination")),
        expected_source
    );
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id
    );
}

/// A peer polling during a move must not cache the soon-to-be-removed source.
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn move_source_read_during_publication_cannot_survive_source_removal() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("source").unwrap();
    std::fs::write(
        root.path().join("source/settings.json"),
        r#"{"hitsPerPage":7}"#,
    )
    .unwrap();
    manager
        .add_documents_sync(
            "source",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"kept", "title":"accepted source record"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let observed = Arc::new(AtomicBool::new(false));
    let reached = Arc::clone(&observed);
    let owned_root = root.path().to_owned();
    let _hook =
        IndexManager::set_replacement_reopen_proof_hook_for_test(move |manager, target, _| {
            if manager.base_path != owned_root || target != "destination" {
                return;
            }
            // Deterministically make the same read as the two-node HTTP poll,
            // after initial cache eviction and before source-directory removal.
            assert_eq!(
                manager.search("source", "", None, None, 10).unwrap().total,
                1
            );
            assert_eq!(manager.get_settings("source").unwrap().hits_per_page, 7);
            reached.store(true, Ordering::SeqCst);
        });
    manager.move_index("source", "destination").await.unwrap();
    assert!(observed.load(Ordering::SeqCst));
    assert_eq!(
        manager
            .search("destination", "", None, None, 10)
            .unwrap()
            .total,
        1
    );
    assert!(!root.path().join("source").exists());
    assert!(matches!(
        manager.search("source", "", None, None, 10),
        Err(FlapjackError::TenantNotFound(name)) if name == "source"
    ));
    manager.create_tenant("source").unwrap();
    assert_eq!(
        manager.get_settings("source").unwrap().hits_per_page,
        crate::index::settings::IndexSettings::default().hits_per_page
    );
    manager.graceful_shutdown().await;
}

/// TODO: Document move_index_precommit_faults_preserve_source_and_destination_without_task.
#[tokio::test]
async fn move_index_precommit_faults_preserve_source_and_destination_without_task() {
    use publication::PublicationFaultPoint;

    for fault in [
        PublicationFaultPoint::BeforeStagingDigest,
        PublicationFaultPoint::DuringStagingSync,
        PublicationFaultPoint::AfterPrepareJournal,
        PublicationFaultPoint::AfterTargetBackup,
        PublicationFaultPoint::AfterStagingPromote,
        PublicationFaultPoint::BeforeCommitJournal,
    ] {
        let temp_dir = TempDir::new().unwrap();
        let manager = IndexManager::new(temp_dir.path());
        create_move_fixture(&manager, "source", "source_marker").await;
        create_move_fixture(&manager, "destination", "destination_marker").await;
        let source_before = tenant_tree_bytes(&temp_dir.path().join("source"));
        let destination_before = tenant_tree_bytes(&temp_dir.path().join("destination"));
        let tasks_before = manager.tasks.len();

        let result = manager
            .move_index_with_fault_for_test("source", "destination", fault)
            .await;

        assert!(result.is_err(), "fault {fault:?} must fail move_index");
        assert_eq!(
            tenant_tree_bytes(&temp_dir.path().join("source")),
            source_before
        );
        assert_eq!(
            tenant_tree_bytes(&temp_dir.path().join("destination")),
            destination_before
        );
        assert_eq!(manager.tasks.len(), tasks_before);
    }
}

/// TODO: Document move_index_retry_converges_after_commit_before_source_cleanup_fault.
#[tokio::test]
async fn move_index_retry_converges_after_commit_before_source_cleanup_fault() {
    use publication::PublicationFaultPoint;

    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    create_move_fixture(&manager, "source", "source_marker").await;
    create_move_fixture(&manager, "destination", "destination_marker").await;
    let source_before = tenant_tree_bytes(&temp_dir.path().join("source"));
    let tasks_before = manager.tasks.len();

    let interrupted = manager
        .move_index_with_fault_for_test(
            "source",
            "destination",
            PublicationFaultPoint::BeforeSourceCleanup,
        )
        .await;

    assert!(interrupted.is_err());
    assert_eq!(
        tenant_tree_bytes(&temp_dir.path().join("source")),
        source_before
    );
    assert_eq!(
        tenant_tree_bytes(&temp_dir.path().join("destination")),
        source_before
    );
    assert_eq!(manager.tasks.len(), tasks_before);

    let task = manager.move_index("source", "destination").await.unwrap();
    assert!(!temp_dir.path().join("source").exists());
    assert_eq!(
        tenant_tree_bytes(&temp_dir.path().join("destination")),
        source_before
    );
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id
    );
}

#[test]
fn manager_mod_stays_under_hard_line_limit() {
    const MANAGER_MOD_HARD_LIMIT: usize = 800;

    let line_count = include_str!("mod.rs").lines().count();
    assert!(
        line_count <= MANAGER_MOD_HARD_LIMIT,
        "engine/src/index/manager/mod.rs must stay at or below {} lines (found {})",
        MANAGER_MOD_HARD_LIMIT,
        line_count
    );
}

/// TODO: Document numeric_task_id_allocator_skips_existing_alias_keys.
#[tokio::test]
async fn numeric_task_id_allocator_skips_existing_alias_keys() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());

    let seed = 4242_i64;
    let task_a = TaskInfo::new("task_alias_a".to_string(), seed, 0);
    let task_b = TaskInfo::new("task_alias_b".to_string(), seed + 1, 0);

    manager.tasks.insert(task_a.id.clone(), task_a.clone());
    manager.tasks.insert(task_a.numeric_id.to_string(), task_a);
    manager.tasks.insert(task_b.id.clone(), task_b.clone());
    manager.tasks.insert(task_b.numeric_id.to_string(), task_b);

    manager
        .next_task_numeric_id
        .store(seed, AtomicOrdering::Relaxed);
    let reserved = manager.next_numeric_task_id("alias");
    assert_eq!(reserved, seed + 2);
}

#[tokio::test]
async fn make_noop_task_registers_numeric_alias_lookup() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());

    let task = manager.make_noop_task("noop_task_alias").unwrap();
    let by_numeric_id = manager.get_task(&task.numeric_id.to_string()).unwrap();

    assert_eq!(by_numeric_id.id, task.id);
    assert!(matches!(by_numeric_id.status, TaskStatus::Succeeded));
}

#[tokio::test]
async fn make_noop_task_applies_the_canonical_per_tenant_retention_cap() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "bounded_noop_tasks";
    // A live index: a name with no folder keeps no list of its own.
    manager.create_tenant(tenant_id).unwrap();

    for _ in 0..(MAX_TASKS_PER_TENANT + 2) {
        manager.make_noop_task(tenant_id).unwrap();
    }

    let canonical_count = manager
        .tasks
        .iter()
        .filter(|entry| entry.key().starts_with("task_bounded_noop_tasks_"))
        .count();
    assert_eq!(
        canonical_count, MAX_TASKS_PER_TENANT,
        "synchronous no-op tasks must use the same retention owner as queued writes"
    );
    assert_eq!(
        manager.tasks.len(),
        MAX_TASKS_PER_TENANT * 2,
        "every retained task must have exactly one numeric lookup alias"
    );
}

#[tokio::test]
async fn concurrent_noop_tasks_cannot_race_past_the_retention_cap() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "concurrent_bounded_noop_tasks";
    // A live index: a name with no folder keeps no list of its own.
    manager.create_tenant(tenant_id).unwrap();

    for task_num in 0..MAX_TASKS_PER_TENANT {
        let numeric_id = 20_000 + task_num as i64;
        let task_id = if task_num % 2 == 0 {
            format!("task_{tenant_id}_seed_{task_num}")
        } else {
            format!("export_{tenant_id}_seed_{task_num}")
        };
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        task.status = TaskStatus::Succeeded;
        // Seed through retention, as production publishes; no cap while seeding.
        manager
            .task_retention
            .insert(&manager.tasks, tenant_id, task, usize::MAX);
    }

    const CONCURRENT_CALLS: usize = 64;
    let start = Arc::new(std::sync::Barrier::new(CONCURRENT_CALLS + 1));
    let mut handles = Vec::with_capacity(CONCURRENT_CALLS);
    for _ in 0..CONCURRENT_CALLS {
        let manager = Arc::clone(&manager);
        let start = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            start.wait();
            manager.make_noop_task(tenant_id).unwrap().numeric_id
        }));
    }
    start.wait();
    let numeric_ids: std::collections::BTreeSet<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(
        numeric_ids.len(),
        CONCURRENT_CALLS,
        "simultaneous tasks must receive distinct numeric aliases"
    );

    let write_prefix = format!("task_{tenant_id}_");
    let export_prefix = format!("export_{tenant_id}_");
    let canonical_count = manager
        .tasks
        .iter()
        .filter(|entry| {
            entry.key().starts_with(&write_prefix) || entry.key().starts_with(&export_prefix)
        })
        .count();
    assert_eq!(
        canonical_count, MAX_TASKS_PER_TENANT,
        "concurrent synchronous tasks must not race past the combined task retention cap"
    );
    assert_eq!(manager.tasks.len(), MAX_TASKS_PER_TENANT * 2);
}

#[tokio::test]
async fn noop_task_retention_reclaims_terminal_export_tasks() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "bounded_export_tasks";
    // A live index: a name with no folder keeps no list of its own.
    manager.create_tenant(tenant_id).unwrap();

    for task_num in 0..MAX_TASKS_PER_TENANT {
        let numeric_id = 30_000 + task_num as i64;
        let task_id = format!("export_{tenant_id}_seed_{task_num}");
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        task.status = TaskStatus::Succeeded;
        // Seed through retention, as production publishes; no cap while seeding.
        manager
            .task_retention
            .insert(&manager.tasks, tenant_id, task, usize::MAX);
    }

    manager.make_noop_task(tenant_id).unwrap();

    let write_prefix = format!("task_{tenant_id}_");
    let export_prefix = format!("export_{tenant_id}_");
    let canonical_count = manager
        .tasks
        .iter()
        .filter(|entry| {
            entry.key().starts_with(&write_prefix) || entry.key().starts_with(&export_prefix)
        })
        .count();
    assert_eq!(canonical_count, MAX_TASKS_PER_TENANT);
    assert_eq!(manager.tasks.len(), MAX_TASKS_PER_TENANT * 2);
}

#[tokio::test]
async fn missing_index_lookups_do_not_allocate_permanent_load_locks() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());

    for missing_number in 0..257 {
        let tenant_id = format!("missing_index_{missing_number}");
        assert!(matches!(
            manager.get_or_load(&tenant_id),
            Err(FlapjackError::TenantNotFound(name)) if name == tenant_id
        ));
    }

    assert_eq!(
        manager.tenant_load_locks.len(),
        0,
        "nonexistent index names must not become permanent registry keys"
    );
}

/// TODO: Document evict_old_tasks_keeps_in_flight_tasks_and_reclaims_terminal_aliases_first.
#[tokio::test]
async fn evict_old_tasks_keeps_in_flight_tasks_and_reclaims_terminal_aliases_first() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "eviction_retention";

    let total_tasks = MAX_TASKS_PER_TENANT + 2;
    let base_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

    for task_num in 0..total_tasks {
        let numeric_id = 10_000 + task_num as i64;
        let task_id = format!("task_{}_{}", tenant_id, task_num);
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        task.created_at = base_time + std::time::Duration::from_secs(task_num as u64);
        task.status = match task_num {
            0 => TaskStatus::Enqueued,
            1 | 2 => TaskStatus::Succeeded,
            _ => TaskStatus::Processing,
        };

        // Seed through retention, as production publishes; no cap while seeding.
        manager
            .task_retention
            .insert(&manager.tasks, tenant_id, task, usize::MAX);
    }

    manager.evict_old_tasks(tenant_id, MAX_TASKS_PER_TENANT);

    let oldest_in_flight = manager
        .get_task("task_eviction_retention_0")
        .expect("oldest in-flight task must not be evicted");
    assert!(matches!(oldest_in_flight.status, TaskStatus::Enqueued));

    for task_num in [1, 2] {
        let task_key = format!("task_{}_{}", tenant_id, task_num);
        let numeric_alias = (10_000 + task_num as i64).to_string();
        assert!(
            !manager.tasks.contains_key(&task_key),
            "terminal canonical task key should be evicted first"
        );
        assert!(
            !manager.tasks.contains_key(&numeric_alias),
            "terminal numeric alias key should be evicted with canonical key"
        );
    }
}

/// TODO: Document wait_for_write_durable_keeps_returned_taskid_resolvable_after_overflow_sweep.
#[tokio::test]
async fn wait_for_write_durable_keeps_returned_taskid_resolvable_after_overflow_sweep() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "durable_task_lookup";

    let total_tasks = MAX_TASKS_PER_TENANT + 2;
    let base_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

    for task_num in 0..total_tasks {
        let numeric_id = 30_000 + task_num as i64;
        let task_id = format!("task_{}_{}", tenant_id, task_num);
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        task.created_at = base_time + std::time::Duration::from_secs(task_num as u64);
        task.status = match task_num {
            0 => TaskStatus::Enqueued,
            1 => TaskStatus::Succeeded,
            _ => TaskStatus::Processing,
        };
        // Seed through retention, as production publishes; no cap while seeding.
        manager
            .task_retention
            .insert(&manager.tasks, tenant_id, task, usize::MAX);
    }

    manager.evict_old_tasks(tenant_id, MAX_TASKS_PER_TENANT);

    let completed_task_id = "task_durable_task_lookup_2";
    let completed_numeric_id = "30002";
    manager.tasks.alter(completed_task_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
    manager.tasks.alter(completed_numeric_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });

    manager
        .wait_for_write_durable(completed_task_id)
        .await
        .expect("wait must observe terminal status");

    let by_numeric = manager
        .get_task(completed_numeric_id)
        .expect("durable write must leave returned numeric taskID resolvable");
    assert_eq!(by_numeric.id, completed_task_id);
    assert!(matches!(by_numeric.status, TaskStatus::Succeeded));
}

#[tokio::test]
async fn completed_write_rejections_are_not_acknowledged_as_success() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let mut task = TaskInfo::new("task_rejected_write_1".into(), 42, 1);
    task.status = TaskStatus::Succeeded;
    task.rejected_count = 1;
    task.rejected_documents.push(crate::types::DocFailure {
        doc_id: "record".into(),
        error: "dimension_mismatch".into(),
        message: "embedder 'test': expected 3 dimensions, got 2".into(),
    });
    manager.insert_task_for_test(task.clone());

    for task_id in [task.id, task.numeric_id.to_string()] {
        let error = manager.wait_for_write_durable(&task_id).await.unwrap_err();
        let FlapjackError::InvalidDocument(message) = error else {
            panic!("expected rejected-document error");
        };
        assert_eq!(message, "embedder 'test': expected 3 dimensions, got 2");
    }
}

/// TODO: Document wait_for_write_durable_reclaims_terminal_overflow_without_new_write.
#[tokio::test]
async fn wait_for_write_durable_reclaims_terminal_overflow_without_new_write() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "idle_tenant_reclaim";

    let total_tasks = MAX_TASKS_PER_TENANT + 2;
    let base_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

    for task_num in 0..total_tasks {
        let numeric_id = 20_000 + task_num as i64;
        let task_id = format!("task_{}_{}", tenant_id, task_num);
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        task.created_at = base_time + std::time::Duration::from_secs(task_num as u64);
        task.status = match task_num {
            0 => TaskStatus::Enqueued,
            1 => TaskStatus::Succeeded,
            _ => TaskStatus::Processing,
        };
        // Seed through retention, as production publishes; no cap while seeding.
        manager
            .task_retention
            .insert(&manager.tasks, tenant_id, task, usize::MAX);
    }

    manager.evict_old_tasks(tenant_id, MAX_TASKS_PER_TENANT);

    let becoming_terminal_id = "task_idle_tenant_reclaim_2";
    let other_terminal_id = "task_idle_tenant_reclaim_4";
    let other_terminal_numeric_id = "20004";
    manager.tasks.alter(becoming_terminal_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
    manager.tasks.alter("20002", |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
    manager.tasks.alter(other_terminal_id, |_, mut task| {
        task.status = TaskStatus::Succeeded;
        task
    });
    manager
        .tasks
        .alter(other_terminal_numeric_id, |_, mut task| {
            task.status = TaskStatus::Succeeded;
            task
        });

    manager
        .wait_for_write_durable(becoming_terminal_id)
        .await
        .expect("wait must observe terminal status");

    assert!(
        manager.tasks.contains_key(becoming_terminal_id),
        "durable wait must preserve the just-returned taskID for immediate lookup compatibility"
    );
    assert!(
        manager.tasks.contains_key("20002"),
        "numeric alias for just-returned taskID must remain resolvable immediately after success"
    );
    assert!(
        !manager.tasks.contains_key(other_terminal_id),
        "durable wait should still reclaim other terminal overflow tasks"
    );
    assert!(
        !manager.tasks.contains_key(other_terminal_numeric_id),
        "reclaimed terminal overflow task must remove numeric alias as well"
    );
}

/// TODO: Document legacy_persistent_admission_task_replays_after_restart_window.
#[tokio::test(flavor = "current_thread")]
async fn legacy_persistent_admission_task_replays_after_restart_window() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_restart_replay";
    let object_id = "write_queue_restart_replay_doc";

    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let task_id = format!("task_{tenant_id}_legacy_replay");
    let numeric_id = 42;
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            task_id,
            numeric_id,
            1,
            vec![WriteAction::Upsert(write_queue_test_document(
                object_id,
                "restart replay coverage",
            ))],
        ))
        .unwrap();
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 1);
    drop(manager);

    let restarted_manager = IndexManager::new(temp_dir.path());
    let replayed_document = wait_for_replayed_document(&restarted_manager, tenant_id, object_id)
        .await
        .expect("restart replay assertion: admitted write_queue task must exist after restart");
    assert_eq!(
        replayed_document.id, object_id,
        "restart replay must preserve the admitted document objectID"
    );
    assert!(
        matches!(
            replayed_document.fields.get("title"),
            Some(FieldValue::Text(title)) if title == "restart replay coverage"
        ),
        "restart replay must preserve the admitted document fields"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "startup reconciliation must clean up the replayed legacy admission record"
    );
}

/// TODO: Document wait_for_replayed_document.
async fn wait_for_replayed_document(
    manager: &IndexManager,
    tenant_id: &str,
    object_id: &str,
) -> Option<Document> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(document) = manager
            .get_document(tenant_id, object_id)
            .expect("restart replay lookup must succeed")
        {
            return Some(document);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// TODO: Document add_documents_write_queue_full_does_not_allocate_task_aliases.
#[tokio::test(flavor = "current_thread")]
async fn add_documents_write_queue_full_does_not_allocate_task_aliases() {
    let temp_dir = TempDir::new().unwrap();
    assert_queue_full_preserves_pre_admission_state(AdmissionCapacityEntryPoint::Upsert, &temp_dir);
}

/// TODO: Document delete_documents_write_queue_full_does_not_allocate_task_aliases.
#[tokio::test(flavor = "current_thread")]
async fn delete_documents_write_queue_full_does_not_allocate_task_aliases() {
    let temp_dir = TempDir::new().unwrap();
    assert_queue_full_preserves_pre_admission_state(AdmissionCapacityEntryPoint::Delete, &temp_dir);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn live_write_admission_bypasses_persistence_and_keeps_manager_contract() {
    let _writer_timeout_guard = WriteQueueWriterAcquireTimeoutEnvGuard::set("5000");
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "live_admission_withdrawal";
    let object_id = "live_admission_doc";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let index = Arc::new(
        Index::create_with_budget(
            &tenant_path,
            crate::index::schema::Schema::builder().build(),
            Arc::new(MemoryBudget::new(MemoryBudgetConfig {
                max_concurrent_writers: 1,
                ..Default::default()
            })),
        )
        .unwrap(),
    );
    manager
        .loaded
        .insert(tenant_id.to_string(), Arc::clone(&index));
    let held_writer = index
        .writer()
        .expect("test precondition: held writer must keep the queued write pending");

    let task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                object_id,
                "live withdrawal coverage",
            )],
        )
        .expect("live admission must still enter through the manager write path");

    assert!(
        tenant_task_snapshot_contains(&manager, tenant_id, &task.id),
        "live admission must preserve the canonical task alias"
    );
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id,
        "live admission must preserve the numeric task alias"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "new live admissions must not create persistent admission records"
    );

    drop(held_writer);
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let document = manager
        .get_document(tenant_id, object_id)
        .unwrap()
        .expect("durable live admission must be indexed successfully");
    assert!(
        matches!(
            document.fields.get("title"),
            Some(FieldValue::Text(title)) if title == "live withdrawal coverage"
        ),
        "durable live admission must preserve the indexed document fields"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "successful live admission cleanup must not depend on a persistent record"
    );

    let capacity_temp_dir = TempDir::new().unwrap();
    assert_queue_full_preserves_pre_admission_state(
        AdmissionCapacityEntryPoint::Upsert,
        &capacity_temp_dir,
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn durable_add_documents_persists_replayable_admission_until_commit() {
    let _writer_timeout_guard = WriteQueueWriterAcquireTimeoutEnvGuard::set("5000");
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "durable_admission_until_commit";
    let object_id = "durable_admission_doc";
    let expected_title = "durable admission coverage";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let index = Arc::new(
        Index::create_with_budget(
            &tenant_path,
            crate::index::schema::Schema::builder().build(),
            Arc::new(MemoryBudget::new(MemoryBudgetConfig {
                max_concurrent_writers: 1,
                ..Default::default()
            })),
        )
        .unwrap(),
    );
    manager
        .loaded
        .insert(tenant_id.to_string(), Arc::clone(&index));
    let held_writer = index
        .writer()
        .expect("test precondition: held writer must keep durable commit pending");

    let durable_write = tokio::spawn({
        let manager = Arc::clone(&manager);
        async move {
            manager
                .add_documents_durable(
                    tenant_id,
                    vec![write_queue_test_document(object_id, expected_title)],
                )
                .await
        }
    });

    let task = wait_for_single_enqueued_tenant_task(&manager, tenant_id).await;
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    let records = store.load_records().unwrap();
    assert_eq!(
        records.len(),
        1,
        "durable admission must persist exactly one replayable record before commit"
    );
    let record = records.first().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let record_path = temp_dir
            .path()
            .join(tenant_id)
            .join("write_admission")
            .join(format!("{:020}.json", record.sequence));
        let mode = std::fs::metadata(&record_path)
            .expect("durable admission record must remain present before commit")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "durable admission records contain full document bodies and must not be group- or world-readable; mode was {mode:o}"
        );
    }
    assert_eq!(
        record.task_id, task.id,
        "durable admission record must use the enqueued canonical task id"
    );
    assert_eq!(
        record.numeric_id, task.numeric_id,
        "durable admission record must use the enqueued numeric task id"
    );
    assert_eq!(record.received_documents, 1);
    match record.actions.as_slice() {
        [WriteAction::Upsert(document)] => {
            assert_eq!(
                document.id, object_id,
                "durable admission record must preserve the upsert object id"
            );
            assert!(
                matches!(
                    document.fields.get("title"),
                    Some(FieldValue::Text(title)) if title == expected_title
                ),
                "durable admission record must preserve the upsert document fields"
            );
        }
        actions => panic!("durable admission must persist one Upsert action, got {actions:?}"),
    }

    drop(held_writer);
    let committed_task = durable_write
        .await
        .expect("durable write task must not panic")
        .expect("durable write must succeed after writer release");
    assert_eq!(committed_task.id, task.id);
    let document = manager
        .get_document(tenant_id, object_id)
        .unwrap()
        .expect("durable write must index the document after writer release");
    assert!(
        matches!(
            document.fields.get("title"),
            Some(FieldValue::Text(title)) if title == expected_title
        ),
        "durable write must preserve the indexed document fields"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "successful durable commit must clean up its admission record"
    );
}

async fn wait_for_single_enqueued_tenant_task(manager: &IndexManager, tenant_id: &str) -> TaskInfo {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let tasks = manager.tenant_tasks_snapshot_for_test(tenant_id);
        if tasks.len() == 1 {
            let task = tasks.into_iter().next().unwrap();
            assert!(
                matches!(task.status, TaskStatus::Enqueued),
                "durable admission checkpoint must observe one enqueued task before writer release, got {:?}",
                task.status
            );
            return task;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for one durable admission task; observed {} tasks",
            tasks.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn durable_add_documents_write_queue_full_returns_queue_full_before_ack_wait() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "durable_write_queue_capacity";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    fill_write_queue_without_admission(&manager, tenant_id);
    let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
    let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);

    let result = manager
        .add_documents_durable(
            tenant_id,
            vec![write_queue_test_document(
                "durable_capacity_doc",
                "durable queue capacity coverage",
            )],
        )
        .await;

    assert!(
        matches!(result, Err(FlapjackError::QueueFull)),
        "durable write must return pre-admission QueueFull before ACK wait, got {result:?}"
    );
    if let Err(error) = &result {
        assert_eq!(error.status_code(), http::StatusCode::TOO_MANY_REQUESTS);
        assert!(
            !matches!(
                error,
                FlapjackError::WriteAckTimeout
                    | FlapjackError::TooManyConcurrentWrites { .. }
                    | FlapjackError::Tantivy(_)
                    | FlapjackError::Io(_)
            ),
            "durable full-channel admission must not surface a 5xx-path error, got {error:?}"
        );
    }
    assert_eq!(tenant_task_key_snapshot(&manager, tenant_id), before_keys);
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        before_records,
        "durable QueueFull must not allocate a new admission record"
    );
    assert!(
        manager.abort_tenant_write_task_for_test(tenant_id),
        "tenant write_queue task should still be abortable after durable capacity probe"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn closed_write_queue_preserves_queue_full_admission_contract() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "closed_write_queue_admission";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    manager
        .add_documents(tenant_id, vec![write_queue_test_document("seed", "seed")])
        .unwrap();
    assert!(manager.abort_tenant_write_task_for_test(tenant_id));
    let closure_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let queue = manager
            .write_queues
            .get(tenant_id)
            .expect("aborted writer queue must remain retained for the closed-channel probe");
        if queue.sender.is_closed() {
            break;
        }
        drop(queue);
        assert!(
            Instant::now() < closure_deadline,
            "aborted writer queue did not close before the bounded admission probe"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
    let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);
    let result = manager.delete_documents(tenant_id, vec!["seed".to_string()]);

    assert!(
        matches!(result, Err(FlapjackError::QueueFull)),
        "closed write queue must retain the legacy retryable QueueFull contract, got {result:?}"
    );
    assert_eq!(tenant_task_key_snapshot(&manager, tenant_id), before_keys);
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        before_records
    );
}

/// TODO: Document every_write_queue_entrypoint_reserves_capacity_before_task_or_admission_allocation.
#[tokio::test(flavor = "current_thread")]
async fn every_write_queue_entrypoint_reserves_capacity_before_task_or_admission_allocation() {
    for entry_point in [
        AdmissionCapacityEntryPoint::Insert,
        AdmissionCapacityEntryPoint::Upsert,
        AdmissionCapacityEntryPoint::ReplicationAdd,
        AdmissionCapacityEntryPoint::Delete,
        AdmissionCapacityEntryPoint::ReplicationDelete,
        AdmissionCapacityEntryPoint::Compact,
    ] {
        let temp_dir = TempDir::new().unwrap();
        assert_queue_full_preserves_pre_admission_state(entry_point, &temp_dir);
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(write_admission_checkpoint_hook)]
async fn full_write_queue_preserves_queue_full_over_invalid_epoch_rejection() {
    for invalid_epoch in [InvalidEpochAdmission::Closed, InvalidEpochAdmission::Stale] {
        assert_queue_full_wins_over_invalid_epoch(invalid_epoch);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn every_write_queue_entrypoint_rejects_closed_epoch_before_task_or_admission_allocation() {
    for entry_point in [
        AdmissionCapacityEntryPoint::Insert,
        AdmissionCapacityEntryPoint::Upsert,
        AdmissionCapacityEntryPoint::ReplicationAdd,
        AdmissionCapacityEntryPoint::Delete,
        AdmissionCapacityEntryPoint::ReplicationDelete,
        AdmissionCapacityEntryPoint::Compact,
    ] {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "write_queue_epoch_closed_table";
        let manager = IndexManager::new(temp_dir.path());
        manager.create_tenant(tenant_id).unwrap();
        let target = publication::PublicationTarget::new(tenant_id).unwrap();
        let fence = publication::compare_and_advance_publication_epoch(
            temp_dir.path(),
            &target,
            publication::PublicationEpoch(0),
        )
        .unwrap();
        let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
        let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);

        let result = entry_point.admit(&manager, tenant_id);

        assert!(
            matches!(result, Err(FlapjackError::IndexPaused(ref index)) if index == tenant_id),
            "{entry_point:?} must map a closed epoch fence to IndexPaused before task allocation, got {result:?}"
        );
        assert_eq!(
            tenant_task_key_snapshot(&manager, tenant_id),
            before_keys,
            "{entry_point:?} closed epoch fence must not allocate task aliases"
        );
        assert_eq!(
            tenant_admission_record_count(temp_dir.path(), tenant_id),
            before_records,
            "{entry_point:?} closed epoch fence must not append an admission record"
        );
        assert!(
            !manager.abort_tenant_write_task_for_test(tenant_id),
            "closed-fence rejection must not create or spawn the tenant write_queue"
        );
        drop(fence);
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(write_admission_checkpoint_hook)]
async fn every_write_queue_entrypoint_rejects_stale_epoch_before_task_or_admission_allocation() {
    for entry_point in [
        AdmissionCapacityEntryPoint::Insert,
        AdmissionCapacityEntryPoint::Upsert,
        AdmissionCapacityEntryPoint::ReplicationAdd,
        AdmissionCapacityEntryPoint::Delete,
        AdmissionCapacityEntryPoint::ReplicationDelete,
        AdmissionCapacityEntryPoint::Compact,
    ] {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "write_queue_epoch_stale_table";
        let manager = IndexManager::new(temp_dir.path());
        manager.create_tenant(tenant_id).unwrap();
        let target = publication::PublicationTarget::new(tenant_id).unwrap();
        let advanced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = IndexManager::set_write_admission_checkpoint_hook_for_test({
            let base_path = temp_dir.path().to_path_buf();
            let target = target.clone();
            let advanced = std::sync::Arc::clone(&advanced);
            move |checkpoint_tenant, checkpoint| {
                if checkpoint_tenant == tenant_id
                    && checkpoint == WriteAdmissionCheckpoint::Captured
                    && !advanced.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    let fence = publication::compare_and_advance_publication_epoch(
                        &base_path,
                        &target,
                        publication::PublicationEpoch(0),
                    )
                    .unwrap();
                    drop(fence);
                }
            }
        });
        let before_keys = tenant_task_key_snapshot(&manager, tenant_id);
        let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);

        let result = entry_point.admit(&manager, tenant_id);

        assert!(
            matches!(result, Err(FlapjackError::IndexPaused(ref index)) if index == tenant_id),
            "{entry_point:?} must map a stale epoch observation to IndexPaused before task allocation, got {result:?}"
        );
        assert_eq!(
            tenant_task_key_snapshot(&manager, tenant_id),
            before_keys,
            "{entry_point:?} stale epoch must not allocate task aliases"
        );
        assert_eq!(
            tenant_admission_record_count(temp_dir.path(), tenant_id),
            before_records,
            "{entry_point:?} stale epoch must not append an admission record"
        );
        assert!(
            !manager.abort_tenant_write_task_for_test(tenant_id),
            "stale-fence rejection must not create or spawn the tenant write_queue"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(write_admission_checkpoint_hook)]
async fn write_queue_epoch_admission_linearizes_between_stale_capture_and_exclusive_advance() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_epoch_concurrency";
    let unrelated_tenant = "write_queue_epoch_unrelated";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    manager.create_tenant(unrelated_tenant).unwrap();
    let harness = EpochAdmissionConcurrencyHarness::new(tenant_id);

    let first_manager = std::sync::Arc::clone(&manager);
    let first = tokio::task::spawn(async move {
        first_manager.add_documents(
            tenant_id,
            vec![write_queue_test_document("first_epoch_doc", "old epoch")],
        )
    });
    harness.wait_for_first_validated_guard();

    let (advance_rx, advance) = spawn_epoch_advance(temp_dir.path().to_path_buf(), tenant_id);
    assert!(
        advance_rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "exclusive epoch advance must wait behind a validated admission guard"
    );

    let stale_manager = std::sync::Arc::clone(&manager);
    let stale = tokio::task::spawn(async move {
        stale_manager.add_documents(
            tenant_id,
            vec![write_queue_test_document("stale_epoch_doc", "stale epoch")],
        )
    });
    harness.wait_for_stale_old_epoch_capture();

    let unrelated = manager
        .add_documents(
            unrelated_tenant,
            vec![write_queue_test_document(
                "unrelated_epoch_doc",
                "unrelated target",
            )],
        )
        .expect("unrelated target admission must not wait on another target epoch");
    assert!(tenant_task_snapshot_contains(
        &manager,
        unrelated_tenant,
        &unrelated.id
    ));
    harness.record_admitted();

    harness.release_first_admission();
    let first_task = first.await.unwrap().unwrap();
    assert!(tenant_task_snapshot_contains(
        &manager,
        tenant_id,
        &first_task.id
    ));
    harness.record_admitted();
    assert_eq!(
        advance_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        publication::PublicationEpoch(1)
    );
    advance.join().unwrap();

    let target_keys_before_stale_validation = tenant_task_key_snapshot(&manager, tenant_id);
    harness.release_stale_admission();
    let stale_result = stale.await.unwrap();
    assert!(
        matches!(stale_result, Err(FlapjackError::IndexPaused(ref index)) if index == tenant_id),
        "stale admission must be refused as IndexPaused with no task ID, got {stale_result:?}"
    );
    harness.record_refused();
    assert_eq!(
        tenant_task_key_snapshot(&manager, tenant_id),
        target_keys_before_stale_validation,
        "stale admission must not allocate task aliases after epoch advance"
    );
    harness.assert_nonzero_class_counts();
}

/// TODO: Document write_queue_pre_admission_store_io_error_rolls_back_without_task_aliases.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_pre_admission_store_io_error_rolls_back_without_task_aliases() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_file_boundary";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let admission_path = temp_dir.path().join(tenant_id).join("write_admission");
    std::fs::write(&admission_path, b"not a directory").unwrap();
    let before_tasks = tenant_task_key_snapshot(&manager, tenant_id);

    let error = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "pre_admission_io_failure_doc",
                "must not be admitted",
            )],
        )
        .expect_err("regular file at write_admission must fail admission append");

    assert!(
        !matches!(error, FlapjackError::QueueFull),
        "admission append failure must surface the underlying non-429 error"
    );
    assert_eq!(
        tenant_task_key_snapshot(&manager, tenant_id),
        before_tasks,
        "pre-admission append failure must not insert canonical or numeric task aliases"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "failed append must leave no complete replayable admission record"
    );

    std::fs::remove_file(&admission_path).unwrap();
    let next_task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "pre_admission_slot_reuse_doc",
                "slot must be reusable",
            )],
        )
        .expect("released reservation must let the next valid operation enter the queue");
    assert!(
        tenant_task_snapshot_contains(&manager, tenant_id, &next_task.id),
        "valid retry must be admitted after the failed append releases its permit"
    );
}

/// TODO: Document write_queue_oplog_open_failure_rejects_write_before_task_allocation.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_oplog_open_failure_rejects_write_before_task_allocation() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_oplog_open_failure";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    std::fs::write(
        temp_dir.path().join(tenant_id).join("oplog"),
        b"not a directory",
    )
    .unwrap();
    let before_tasks = tenant_task_key_snapshot(&manager, tenant_id);

    let error = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "oplog_open_failure_doc",
                "must not be admitted",
            )],
        )
        .expect_err("oplog open failure must reject production write admission");

    assert!(
        !matches!(error, FlapjackError::QueueFull),
        "oplog open failure is reconciliation evidence failure, not capacity backpressure"
    );
    assert_eq!(
        tenant_task_key_snapshot(&manager, tenant_id),
        before_tasks,
        "oplog open failure must happen before canonical or numeric task allocation"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "oplog open failure must not create admission records"
    );
}

/// TODO: Document write_queue_complete_admission_corruption_fails_tenant_open.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_complete_admission_corruption_fails_tenant_open() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_corrupt_admission";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    drop(manager);

    write_corrupt_complete_admission_record(temp_dir.path(), tenant_id);

    let restarted = IndexManager::new(temp_dir.path());
    let error = restarted
        .get_document(tenant_id, "any")
        .expect_err("complete corrupt admission record must fail tenant open");
    assert!(
        matches!(error, FlapjackError::Json(_)),
        "complete admission corruption must surface a startup/open error, got {error:?}"
    );
    assert_eq!(
        restarted.loaded_count(),
        0,
        "failed admission startup validation must not leave the tenant cached as loaded"
    );
    let repeated_error = restarted
        .get_document(tenant_id, "any")
        .expect_err("complete corrupt admission record must keep failing tenant open");
    assert!(
        matches!(repeated_error, FlapjackError::Json(_)),
        "complete admission corruption must remain a sticky startup/open error, got {repeated_error:?}"
    );
}

/// TODO: Document write_queue_create_tenant_corrupt_admission_failure_is_not_cached.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_create_tenant_corrupt_admission_failure_is_not_cached() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_create_tenant_corrupt_admission";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    drop(manager);

    write_corrupt_complete_admission_record(temp_dir.path(), tenant_id);

    let restarted = IndexManager::new(temp_dir.path());
    let error = restarted
        .create_tenant(tenant_id)
        .expect_err("existing tenant create/load must validate corrupt admission records");
    assert!(
        matches!(error, FlapjackError::Json(_)),
        "corrupt admission record must fail create_tenant startup validation, got {error:?}"
    );
    assert_eq!(
        restarted.loaded_count(),
        0,
        "create_tenant failure must not cache the tenant as loaded"
    );
    let repeated_error = restarted
        .get_document(tenant_id, "any")
        .expect_err("failed create_tenant validation must not let later loads bypass admission");
    assert!(
        matches!(repeated_error, FlapjackError::Json(_)),
        "later open must keep failing on corrupt admission, got {repeated_error:?}"
    );
}

/// TODO: Document write_queue_incomplete_admission_tail_is_ignored_and_removed.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_incomplete_admission_tail_is_ignored_and_removed() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_incomplete_admission";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    drop(manager);

    let admission_dir = temp_dir.path().join(tenant_id).join("write_admission");
    std::fs::create_dir_all(&admission_dir).unwrap();
    let tail_path = admission_dir.join("00000000000000000001.tmp");
    std::fs::write(&tail_path, b"incomplete").unwrap();

    let restarted = IndexManager::new(temp_dir.path());
    assert!(
        restarted
            .get_document(tenant_id, "missing")
            .unwrap()
            .is_none(),
        "incomplete never-replayable admission tail must not block tenant open"
    );
    assert!(
        !tail_path.exists(),
        "incomplete admission tail should be removed during validation"
    );
}

/// TODO: Document write_queue_replay_failure_blocks_startup_before_live_admission.
#[tokio::test(flavor = "current_thread")]
async fn write_queue_replay_failure_blocks_startup_before_live_admission() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_replay_startup_failure";
    let object_id = "replay_startup_failure_doc";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    drop(manager);

    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            format!("task_{}_pending", tenant_id),
            10_001,
            1,
            vec![WriteAction::Upsert(write_queue_test_document(
                object_id,
                "must not replay through corrupt settings",
            ))],
        ))
        .unwrap();
    std::fs::write(
        temp_dir.path().join(tenant_id).join("settings.json"),
        b"{not-json",
    )
    .unwrap();

    let restarted = IndexManager::new(temp_dir.path());
    let startup_error = restarted
        .get_document(tenant_id, object_id)
        .expect_err("replay startup failure must fail tenant open before returning a live queue");
    assert!(
        matches!(startup_error, FlapjackError::Json(_)),
        "replay startup failure must surface its underlying error, got {startup_error:?}"
    );
    assert_eq!(
        restarted.loaded_count(),
        0,
        "replay startup failure must not cache the tenant as loaded"
    );

    let before_records = tenant_admission_record_count(temp_dir.path(), tenant_id);
    let live_error = restarted
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "live_after_replay_failure",
                "must not be admitted",
            )],
        )
        .expect_err("live write admission must stay blocked while replay startup fails");
    assert!(
        matches!(live_error, FlapjackError::Json(_)),
        "live write must see the replay startup error, got {live_error:?}"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        before_records,
        "live write must not append a new admission record behind failed startup replay"
    );
}

#[test]
fn write_admission_append_uses_recovered_sequence_state_without_scanning() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_recovered_sequence";
    std::fs::create_dir_all(temp_dir.path().join(tenant_id)).unwrap();

    let initial_store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    initial_store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            format!("task_{tenant_id}_recovered"),
            19_999,
            1,
            vec![WriteAction::Delete("recovered_document".to_string())],
        ))
        .unwrap();
    drop(initial_store);

    let recovered_store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    let recovery_load_count = recovered_store.load_records_unlocked_call_count_for_test();
    assert_eq!(
        recovery_load_count, 1,
        "open must perform one recovery scan"
    );

    let appended_sequences = ["first", "second"]
        .into_iter()
        .enumerate()
        .map(|(offset, suffix)| {
            recovered_store
                .append_record(WriteAdmissionRecord::new(
                    write_admission_ticket(tenant_id),
                    format!("task_{tenant_id}_{suffix}"),
                    20_000 + offset as i64,
                    1,
                    vec![WriteAction::Delete(format!("document_{offset}"))],
                ))
                .unwrap()
                .sequence
        })
        .collect::<Vec<_>>();

    assert_eq!(appended_sequences, vec![2, 3]);
    assert_eq!(
        recovered_store.load_records_unlocked_call_count_for_test(),
        recovery_load_count,
        "successful appends must use recovered sequence state without rescanning admission records"
    );
}

/// TODO: Document write_admission_first_directory_create_requires_tenant_directory_sync.
#[cfg(unix)]
#[test]
fn write_admission_first_directory_create_requires_tenant_directory_sync() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_first_parent_sync";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = store.append_record(WriteAdmissionRecord::new(
        write_admission_ticket(tenant_id),
        format!("task_{}_first", tenant_id),
        20_001,
        1,
        vec![WriteAction::Delete("missing".to_string())],
    ));
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        result.is_err(),
        "first write_admission directory creation must fail if the tenant directory cannot be synced"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "failed first directory transition must not publish a replayable record"
    );
    assert!(
        !tenant_path.join("write_admission").exists(),
        "failed first directory transition must roll back the directory so retry repeats the parent sync"
    );

    let retry_task_id = format!("task_{}_retry", tenant_id);
    let retry_record = store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            retry_task_id.clone(),
            20_002,
            1,
            vec![WriteAction::Delete("missing".to_string())],
        ))
        .expect("retry must durably admit after the tenant directory becomes syncable");
    assert_eq!(retry_record.task_id, retry_task_id);
    assert_eq!(
        retry_record.sequence, 2,
        "failed append sequence must remain consumed because gaps are harmless"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        1,
        "retry must publish exactly one replayable record"
    );
}

/// TODO: Document write_admission_last_directory_remove_requires_tenant_directory_sync.
#[cfg(unix)]
#[test]
fn write_admission_last_directory_remove_requires_tenant_directory_sync() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_last_parent_sync";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            format!("task_{}_last", tenant_id),
            20_002,
            1,
            vec![WriteAction::Delete("missing".to_string())],
        ))
        .unwrap();
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = store.remove_task(&format!("task_{}_last", tenant_id));
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        result.is_err(),
        "last write_admission directory removal must fail if the tenant directory cannot be synced"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        1,
        "cleanup failure must preserve the replayable record for restart reconciliation"
    );
}

#[test]
fn write_admission_remove_directory_failure_restores_record() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_remove_directory_failure";
    std::fs::create_dir_all(temp_dir.path().join(tenant_id)).unwrap();
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    let task_id = format!("task_{tenant_id}_last");
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            task_id.clone(),
            25_001,
            1,
            vec![WriteAction::Delete("missing".to_string())],
        ))
        .unwrap();

    let admission_dir = temp_dir.path().join(tenant_id).join("write_admission");
    let unexpected_path = admission_dir.join("unexpected");
    let hook_path = unexpected_path.clone();
    store.set_before_empty_directory_remove_hook(move || {
        std::fs::write(hook_path, b"blocks directory removal").unwrap();
    });

    store
        .remove_task(&task_id)
        .expect_err("non-empty admission directory must fail last-record cleanup");
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        1,
        "directory cleanup failure must restore the removed admission record"
    );

    std::fs::remove_file(unexpected_path).unwrap();
    store
        .remove_task(&task_id)
        .expect("cleanup retry must remove the restored record");
    assert!(
        !admission_dir.exists(),
        "cleanup retry must remove the now-empty admission directory"
    );
}

/// TODO: Document write_admission_batch_cleanup_failure_preserves_all_replayable_records.
#[cfg(unix)]
#[test]
fn write_admission_batch_cleanup_failure_preserves_all_replayable_records() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_batch_cleanup_failure";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    let task_ids = [
        format!("task_{}_first", tenant_id),
        format!("task_{}_second", tenant_id),
    ];
    for (offset, task_id) in task_ids.iter().enumerate() {
        store
            .append_record(WriteAdmissionRecord::new(
                write_admission_ticket(tenant_id),
                task_id.clone(),
                30_000 + offset as i64,
                1,
                vec![WriteAction::Delete(format!("doc_{offset}"))],
            ))
            .unwrap();
    }
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = store.remove_tasks(task_ids.iter().map(String::as_str));
    std::fs::set_permissions(&tenant_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        result.is_err(),
        "batched cleanup must fail if the tenant directory cannot be synced"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        task_ids.len(),
        "batched cleanup failure must preserve every replayable record in the committed batch"
    );

    store
        .remove_tasks(task_ids.iter().map(String::as_str))
        .expect("cleanup retry must use the unchanged live-record state");
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "cleanup retry must durably remove every restored admission record"
    );
    assert!(
        !tenant_path.join("write_admission").exists(),
        "cleanup retry must remove the admission directory after its last live records"
    );
}

#[test]
#[serial_test::serial(write_admission_directory_lifecycle)]
fn write_queue_admission_append_and_last_record_removal_are_atomic() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_concurrent_directory_lifecycle";
    std::fs::create_dir_all(temp_dir.path().join(tenant_id)).unwrap();
    let store = Arc::new(WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap());
    let removed_task_id = format!("task_{tenant_id}_removed");
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            removed_task_id.clone(),
            40_001,
            1,
            vec![WriteAction::Delete("old_document".to_string())],
        ))
        .unwrap();

    let (removal_reached_tx, removal_reached_rx) = std::sync::mpsc::sync_channel(1);
    let (resume_removal_tx, resume_removal_rx) = std::sync::mpsc::sync_channel(1);
    store.set_before_empty_directory_remove_hook(move || {
        removal_reached_tx.send(()).unwrap();
        resume_removal_rx.recv().unwrap();
    });

    let removal_store = Arc::clone(&store);
    let removal = std::thread::spawn(move || removal_store.remove_task(&removed_task_id));
    removal_reached_rx.recv().unwrap();

    let appended_task_id = format!("task_{tenant_id}_appended");
    let append_store = Arc::clone(&store);
    let append_task_id = appended_task_id.clone();
    let (append_contended_tx, append_contended_rx) = std::sync::mpsc::sync_channel(1);
    store.set_lifecycle_contention_hook(move || append_contended_tx.send(()).unwrap());
    let append = std::thread::spawn(move || {
        append_store.append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            append_task_id,
            40_002,
            1,
            vec![WriteAction::Delete("new_document".to_string())],
        ))
    });
    append_contended_rx
        .recv()
        .expect("append must contend while last-record removal owns the directory lifecycle");
    resume_removal_tx.send(()).unwrap();
    removal
        .join()
        .unwrap()
        .expect("last-record removal must not fail when an append races it");
    append
        .join()
        .unwrap()
        .expect("append during last-record removal must succeed");

    let records = store.load_records().unwrap();
    assert_eq!(
        records
            .iter()
            .map(|record| record.task_id.as_str())
            .collect::<Vec<_>>(),
        vec![appended_task_id.as_str()],
        "the removed record must stay removed and the concurrently appended record must remain live"
    );
    assert!(
        temp_dir
            .path()
            .join(tenant_id)
            .join("write_admission")
            .is_dir(),
        "a live admission record must retain its store directory"
    );
}

/// Group-commit contract: concurrent admissions that are all staged (renamed into
/// place) before any of them publishes must share a single directory flush, and no
/// caller may return until its own record is crash-safe on disk. The `after_stage`
/// barrier makes the coalescing deterministic — instrumentation, not timing — so the
/// flush count is an exact `1`, not a flaky "usually fewer".
#[test]
fn write_queue_admission_concurrent_appends_coalesce_into_one_durable_flush() {
    const CONCURRENT_ADMISSIONS: usize = 4;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_admission_group_commit_flush";
    std::fs::create_dir_all(temp_dir.path().join(tenant_id)).unwrap();
    let store = Arc::new(WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap());

    // Hold every appender at a barrier after it has staged (renamed) its record but
    // before it publishes, so all renames are on disk before the first flush leader
    // captures its "all tickets up to here" bound.
    let staged_barrier = Arc::new(std::sync::Barrier::new(CONCURRENT_ADMISSIONS));
    store.set_after_stage_hook({
        let staged_barrier = Arc::clone(&staged_barrier);
        move || {
            staged_barrier.wait();
        }
    });

    let admissions = (0..CONCURRENT_ADMISSIONS)
        .map(|offset| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                store.append_record(WriteAdmissionRecord::new(
                    write_admission_ticket(tenant_id),
                    format!("task_group_commit_{offset}"),
                    50_000 + offset as i64,
                    1,
                    vec![WriteAction::Delete(format!("group_doc_{offset}"))],
                ))
            })
        })
        .collect::<Vec<_>>();

    let admitted_sequences = admissions
        .into_iter()
        .map(|handle| {
            handle
                .join()
                .unwrap()
                .expect("admission must not return before its record is crash-safe")
                .sequence
        })
        .collect::<Vec<_>>();

    assert_eq!(
        store.directory_flush_call_count_for_test(),
        1,
        "concurrent admissions staged behind a shared barrier must coalesce into exactly one directory flush"
    );

    // Every admission that returned must be durably readable — proving no caller was
    // handed an admitted task before its own record was crash-safe.
    let mut recovered_task_ids = store
        .load_records()
        .unwrap()
        .into_iter()
        .map(|record| record.task_id)
        .collect::<Vec<_>>();
    recovered_task_ids.sort();
    let mut expected_task_ids = (0..CONCURRENT_ADMISSIONS)
        .map(|offset| format!("task_group_commit_{offset}"))
        .collect::<Vec<_>>();
    expected_task_ids.sort();
    assert_eq!(
        recovered_task_ids, expected_task_ids,
        "every returned admission must be durably persisted on disk"
    );

    let mut sorted_sequences = admitted_sequences;
    sorted_sequences.sort_unstable();
    assert_eq!(
        sorted_sequences,
        (1..=CONCURRENT_ADMISSIONS as u64).collect::<Vec<_>>(),
        "each concurrent admission must receive a unique gap-free sequence"
    );
}

/// TODO: Document write_queue_committed_unpruned_admission_reconciles_without_reapplying.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn write_queue_committed_unpruned_admission_reconciles_without_reapplying() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_committed_unpruned";
    let object_id = "committed_unpruned_doc";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                object_id,
                "original committed value",
            )],
        )
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let seq_before = manager.get_oplog(tenant_id).unwrap().current_seq();

    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            task.id.clone(),
            task.numeric_id,
            1,
            vec![WriteAction::Upsert(write_queue_test_document(
                object_id,
                "replayed side effect",
            ))],
        ))
        .unwrap();
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 1);
    drop(manager);

    let restarted = IndexManager::new(temp_dir.path());
    let document = restarted
        .get_document(tenant_id, object_id)
        .unwrap()
        .expect("committed document must remain visible after restart");
    assert!(
        matches!(
            document.fields.get("title"),
            Some(FieldValue::Text(title)) if title == "original committed value"
        ),
        "committed admission reconciliation must not replay duplicate side effects"
    );
    assert_eq!(
        restarted.get_oplog(tenant_id).unwrap().current_seq(),
        seq_before,
        "reconciled committed admission must not append oplog side effects again"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        0,
        "committed admission record must be pruned during startup reconciliation"
    );
}

/// TODO: Document post_admission_write_queue_abort_returns_write_ack_timeout_and_keeps_task.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn post_admission_write_queue_abort_returns_write_ack_timeout_and_keeps_task() {
    const ABORTED_CONSUMER_DEADLINE: Duration = Duration::from_millis(25);
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_durable_timeout";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();

    let task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "write_queue_timeout_doc",
                "post admission timeout coverage",
            )],
        )
        .unwrap();
    assert!(
        tenant_task_snapshot_contains(&manager, tenant_id, &task.id),
        "accepted write_queue task must be visible before aborting the consumer"
    );
    assert!(
        manager.abort_tenant_write_task_for_test(tenant_id),
        "tenant write_queue consumer must be aborted after admission"
    );

    let result = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, ABORTED_CONSUMER_DEADLINE)
        .await;
    assert!(
        matches!(result, Err(FlapjackError::WriteNotApplied)),
        "a compensated stopped write must report its known no-apply outcome, got {result:?}"
    );
    let canonical_task = manager
        .get_task(&task.id)
        .expect("accepted task must remain inspectable after durable timeout");
    assert!(
        matches!(canonical_task.status, TaskStatus::Failed(_)),
        "successful compensation must finish the accepted task, got {:?}",
        canonical_task.status
    );
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id,
        "numeric task alias must remain inspectable after durable timeout"
    );
    assert_eq!(
        manager
            .get_task(&task.numeric_id.to_string())
            .unwrap()
            .status,
        canonical_task.status,
        "both task identities must expose the same terminal outcome"
    );
    let repeated = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, ABORTED_CONSUMER_DEADLINE)
        .await;
    assert!(
        matches!(repeated, Err(FlapjackError::WriteNotApplied)),
        "rereading a compensated task must retain the known no-apply outcome, got {repeated:?}"
    );
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn active_slow_write_does_not_return_success_before_finalization() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "active_slow_durable_timeout";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let _commit_delay =
        crate::index::write_queue::delay_commits_for_test(tenant_id, Duration::from_millis(1_250));

    let task = manager
        .admit_documents_durable(
            tenant_id,
            vec![write_queue_test_document(
                "active_slow_document",
                "must not be acknowledged before commit",
            )],
        )
        .unwrap();
    let result = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, Duration::from_millis(25))
        .await;

    assert!(
        matches!(result, Err(FlapjackError::WriteAckTimeout)),
        "an active unfinalized write must remain retryable, got {result:?}"
    );
    assert!(
        matches!(
            manager.get_task(&task.id).unwrap().status,
            TaskStatus::Enqueued | TaskStatus::Processing
        ),
        "the timeout response must precede finalization in this regression"
    );
}

/// TODO: Document post_admission_write_queue_writer_slot_contention_returns_too_many_concurrent_writes.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn post_admission_write_queue_writer_slot_contention_returns_too_many_concurrent_writes() {
    // Outlasts the 25ms writer-acquire window below, so the wait ends on the
    // contention failure the assertion names rather than on its own deadline.
    const WRITER_CONTENTION_DEADLINE: Duration = Duration::from_millis(750);
    let _writer_timeout_guard = WriteQueueWriterAcquireTimeoutEnvGuard::set("25");
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "write_queue_writer_slot_contention";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let index = Arc::new(
        Index::create_with_budget(
            &tenant_path,
            crate::index::schema::Schema::builder().build(),
            Arc::new(MemoryBudget::new(MemoryBudgetConfig {
                max_concurrent_writers: 1,
                ..Default::default()
            })),
        )
        .unwrap(),
    );
    manager
        .loaded
        .insert(tenant_id.to_string(), Arc::clone(&index));
    let _held_writer = index
        .writer()
        .expect("test precondition: held writer must consume the tenant's only writer slot");

    let task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "writer_slot_contention_doc",
                "writer contention coverage",
            )],
        )
        .expect("writer-slot contention is post-admission and must not reject as QueueFull");
    assert!(
        tenant_task_snapshot_contains(&manager, tenant_id, &task.id),
        "task must be admitted before writer-slot contention is observed"
    );

    let result = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, WRITER_CONTENTION_DEADLINE)
        .await;
    assert!(
        matches!(
            result,
            Err(FlapjackError::TooManyConcurrentWrites { current: _, max: 1 })
        ),
        "post-admission writer-slot contention must surface TooManyConcurrentWrites/503, not QueueFull/429 or timeout; got {result:?}"
    );
    let failed_task = manager
        .get_task(&task.id)
        .expect("failed admitted task must remain inspectable by canonical task id");
    assert!(
        matches!(&failed_task.status, TaskStatus::Failed(message) if message.contains("Too many concurrent writes")),
        "failed task must retain the writer-slot contention failure, got {:?}",
        failed_task.status
    );
    assert_eq!(
        manager.get_task(&task.numeric_id.to_string()).unwrap().id,
        task.id,
        "numeric task alias must remain inspectable after writer-slot contention"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(write_queue_commit_failure_hook)]
async fn failed_commit_does_not_change_searcher_count() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "failed_commit_searcher_count";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let initial_task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "committed_before_failure",
                "stable searchable document",
            )],
        )
        .unwrap();
    manager
        .wait_for_write_durable(&initial_task.id)
        .await
        .unwrap();
    let count_before_failure = manager
        .tenant_doc_count(tenant_id)
        .expect("loaded tenant must expose its searcher-backed count");
    assert_eq!(count_before_failure, 1);

    let _commit_failure = crate::index::write_queue::fail_next_commit_for_test(tenant_id);
    let failed_task = manager
        .add_documents(
            tenant_id,
            vec![write_queue_test_document(
                "must_not_become_searchable",
                "injected commit failure",
            )],
        )
        .unwrap();
    let durable_result = manager.wait_for_write_durable(&failed_task.id).await;

    assert!(
        matches!(durable_result, Err(FlapjackError::Tantivy(_))),
        "the injected commit failure must reach the durable caller, got {durable_result:?}"
    );
    assert_eq!(
        manager.tenant_doc_count(tenant_id),
        Some(count_before_failure),
        "a failed commit must leave the searcher-backed count byte-identical"
    );
    assert!(
        matches!(
            manager.get_task(&failed_task.id).map(|task| task.status),
            Ok(TaskStatus::Failed(_))
        ),
        "the task associated with the failed commit must be terminal Failed"
    );
}

#[derive(Clone, Copy, Debug)]
struct FinalizationBoundarySpec {
    name: &'static str,
    fault_point: FinalizationFaultPoint,
    expected_count_after_recovery: u64,
    // Admission records still on disk when the caller observes terminal failure,
    // before restart reconciliation. B1 fails pre-Tantivy-commit and compensation
    // already dropped its record (0); every post-commit boundary keeps its record
    // until recovery (1). Owned here so the storage proof and the refusal proof
    // read one value instead of each restating the fault-point comparison.
    expected_admission_records_before_restart: usize,
}

fn finalization_boundary_specs() -> [FinalizationBoundarySpec; 6] {
    [
        FinalizationBoundarySpec {
            name: "b1_after_oplog_append_before_tantivy_commit",
            fault_point: FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
            // DUR-1: the batch failed before its Tantivy commit, so compensation
            // retracts its oplog + admission state and only the baseline survives.
            expected_count_after_recovery: 1,
            expected_admission_records_before_restart: 0,
        },
        FinalizationBoundarySpec {
            name: "b2_after_tantivy_commit_before_version_receipts",
            fault_point: FinalizationFaultPoint::AfterTantivyCommitBeforeVersionReceipts,
            expected_count_after_recovery: 3,
            expected_admission_records_before_restart: 1,
        },
        FinalizationBoundarySpec {
            name: "b3_inside_version_receipt_transaction",
            fault_point: FinalizationFaultPoint::AfterFirstVersionReceiptStatement,
            expected_count_after_recovery: 3,
            expected_admission_records_before_restart: 1,
        },
        FinalizationBoundarySpec {
            name: "b4_after_version_transaction_before_committed_seq",
            fault_point: FinalizationFaultPoint::AfterVersionTransactionBeforeCommittedSeq,
            expected_count_after_recovery: 3,
            expected_admission_records_before_restart: 1,
        },
        FinalizationBoundarySpec {
            name: "b5_after_committed_seq_before_oplog_truncation",
            fault_point: FinalizationFaultPoint::AfterCommittedSeqBeforeOplogTruncation,
            expected_count_after_recovery: 3,
            expected_admission_records_before_restart: 1,
        },
        FinalizationBoundarySpec {
            name: "b6_after_oplog_truncation_before_admission_ack",
            fault_point: FinalizationFaultPoint::AfterOplogTruncationBeforeAdmissionAck,
            expected_count_after_recovery: 3,
            // B6 truncated the oplog but never acked admission, so the admission
            // record is still on disk until restart reconciliation.
            expected_admission_records_before_restart: 1,
        },
    ]
}

fn replicated_doc(object_id: &str, title: &str) -> Document {
    write_queue_test_document(object_id, title)
}

fn assert_version_tuple(
    manager: &IndexManager,
    tenant_id: &str,
    object_id: &str,
    expected: &crate::index::version_store::VersionRecord,
) {
    assert_eq!(
        manager.get_object_version(tenant_id, object_id).unwrap(),
        Some(expected.clone()),
        "{object_id} must retain the exact expected conflict tuple"
    );
}

async fn create_failed_boundary_run(
    temp_dir: &TempDir,
    tenant_id: &str,
    spec: FinalizationBoundarySpec,
) -> FailedBoundaryRun {
    let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
    manager.create_tenant(tenant_id).unwrap();
    manager
        .add_documents_sync(
            tenant_id,
            vec![write_queue_test_document("baseline", "published")],
        )
        .await
        .unwrap();
    assert_searcher_count(&manager, tenant_id, 1);

    let _fault =
        crate::index::write_queue::fail_next_finalization_for_test(tenant_id, spec.fault_point);
    let task = manager
        .admit_replicated_documents_durable_for_test(
            tenant_id,
            vec![
                (
                    replicated_doc("boundary-a", "first durable receipt"),
                    ReplicatedWriteOrigin::new(10_000, "node-a".to_string()).with_origin_seq(100),
                ),
                (
                    replicated_doc("boundary-b", "second durable receipt"),
                    ReplicatedWriteOrigin::new(20_000, "node-b".to_string()).with_origin_seq(101),
                ),
            ],
        )
        .unwrap();
    assert!(manager.wait_for_write_durable(&task.id).await.is_err());
    let target_receipt_seq = manager
        .get_oplog(tenant_id)
        .unwrap()
        .current_seq()
        .checked_sub(1)
        .expect("multi-receipt boundary batch must have a first target receipt");
    FailedBoundaryRun {
        manager,
        task,
        target_receipt_seq,
    }
}

struct FailedBoundaryRun {
    manager: Arc<IndexManager>,
    task: TaskInfo,
    target_receipt_seq: u64,
}

fn assert_failed_boundary_storage(
    temp_dir: &TempDir,
    tenant_id: &str,
    spec: FinalizationBoundarySpec,
    run: &FailedBoundaryRun,
) {
    let canonical_task = run.manager.get_task(&run.task.id).unwrap();
    assert_eq!(
        canonical_task.id, run.task.id,
        "canonical task lookup must resolve to the failed boundary task"
    );
    let numeric_task = run
        .manager
        .get_task(&run.task.numeric_id.to_string())
        .unwrap();
    assert_eq!(
        numeric_task.id, run.task.id,
        "numeric task alias must resolve to the failed boundary task"
    );
    assert_eq!(
        numeric_task.numeric_id, run.task.numeric_id,
        "numeric task alias must preserve the failed boundary numeric id"
    );
    let failed_status = canonical_task.status;
    let numeric_status = numeric_task.status;
    assert!(
        matches!(&failed_status, TaskStatus::Failed(_)),
        "{} task canonical lookup must reach terminal Failed before restart; got {failed_status:?}",
        spec.name
    );
    assert!(
        matches!(&numeric_status, TaskStatus::Failed(_)),
        "{} task numeric alias must reach terminal Failed before restart; got {numeric_status:?}",
        spec.name
    );
    assert_searcher_count(&run.manager, tenant_id, 1);
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        spec.expected_admission_records_before_restart
    );

    if spec.fault_point == FinalizationFaultPoint::AfterFirstVersionReceiptStatement {
        let store =
            crate::index::version_store::VersionStore::open(&temp_dir.path().join(tenant_id))
                .unwrap();
        assert_eq!(store.get("boundary-a").unwrap(), None);
        assert_eq!(store.get("boundary-b").unwrap(), None);
        assert!(!store.contains_finalized_task(&run.task.id).unwrap());
    }
    let oldest_seq = run.manager.get_oplog(tenant_id).unwrap().oldest_seq();
    if spec.fault_point == FinalizationFaultPoint::AfterCommittedSeqBeforeOplogTruncation {
        assert!(oldest_seq.unwrap() <= run.target_receipt_seq);
    }
    if spec.fault_point == FinalizationFaultPoint::AfterOplogTruncationBeforeAdmissionAck {
        assert!(oldest_seq.is_none_or(|oldest| oldest > run.target_receipt_seq));
    }
}

async fn assert_failed_boundary_refuses_writes(
    temp_dir: &TempDir,
    tenant_id: &str,
    spec: FinalizationBoundarySpec,
    manager: &IndexManager,
) {
    let drained_worker_result = manager
        .write_task_handles
        .get(tenant_id)
        .expect("failed durable batch must retain the tenant write worker handle to drain")
        .drain(tenant_id.to_string())
        .await;
    assert!(drained_worker_result.is_err());
    // Every finalization boundary leaves the tenant writer dead, so a follow-up
    // write must be refused outright rather than silently admitted onto a worker
    // that can never finalize it. The only boundary-specific value is how many
    // admission records survive the refusal, owned by the spec and cross-checked
    // before restart in assert_failed_boundary_storage.
    let refused_write = manager.add_documents(
        tenant_id,
        vec![write_queue_test_document(
            "must_wait_for_recovery",
            "must not finalize on a failed worker",
        )],
    );
    assert!(
        matches!(refused_write, Err(FlapjackError::QueueFull)),
        "{} must refuse post-failure writes with QueueFull; got {refused_write:?}",
        spec.name
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        spec.expected_admission_records_before_restart,
        "{} must not durably admit a write refused after terminal failure beyond its surviving admission records",
        spec.name
    );
    assert_searcher_count(manager, tenant_id, 1);
}

async fn assert_boundary_recovered(
    temp_dir: &TempDir,
    tenant_id: &str,
    spec: FinalizationBoundarySpec,
    target_receipt_seq: u64,
) {
    let restarted = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
    restarted.get_or_load(tenant_id).unwrap();
    assert_searcher_count(&restarted, tenant_id, spec.expected_count_after_recovery);
    if spec.fault_point == FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit {
        // B1 committed nothing; compensation retracted both durable receipts, so
        // the baseline remains searchable and neither rejected document or
        // boundary version is resurrected on recovery.
        let baseline = restarted
            .get_document(tenant_id, "baseline")
            .unwrap()
            .expect("B1 recovery must preserve the baseline document");
        assert_eq!(baseline.id, "baseline");
        assert!(
            restarted
                .get_document(tenant_id, "boundary-a")
                .unwrap()
                .is_none(),
            "B1 must not make boundary-a searchable after compensation"
        );
        assert!(
            restarted
                .get_document(tenant_id, "boundary-b")
                .unwrap()
                .is_none(),
            "B1 must not make boundary-b searchable after compensation"
        );
        assert_eq!(
            restarted
                .get_object_version(tenant_id, "boundary-a")
                .unwrap(),
            None,
            "B1 must not resurrect boundary-a after compensation"
        );
        assert_eq!(
            restarted
                .get_object_version(tenant_id, "boundary-b")
                .unwrap(),
            None,
            "B1 must not resurrect boundary-b after compensation"
        );
    } else {
        assert_version_tuple(
            &restarted,
            tenant_id,
            "boundary-a",
            &crate::index::version_store::VersionRecord::new(10_000, "node-a", false, 2)
                .with_origin_proof(
                    100,
                    crate::index::oplog::upsert_effect_digest(&replicated_doc(
                        "boundary-a",
                        "first durable receipt",
                    )),
                ),
        );
        assert_version_tuple(
            &restarted,
            tenant_id,
            "boundary-b",
            &crate::index::version_store::VersionRecord::new(20_000, "node-b", false, 3)
                .with_origin_proof(
                    101,
                    crate::index::oplog::upsert_effect_digest(&replicated_doc(
                        "boundary-b",
                        "second durable receipt",
                    )),
                ),
        );
    }
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 0);
    if spec.fault_point == FinalizationFaultPoint::AfterCommittedSeqBeforeOplogTruncation {
        restarted
            .get_oplog(tenant_id)
            .unwrap()
            .rotate_segment_for_test()
            .unwrap();
        restarted
            .add_documents_sync(
                tenant_id,
                vec![write_queue_test_document("b5_resume", "resumes truncation")],
            )
            .await
            .unwrap();
        let oldest_after_resume = restarted.get_oplog(tenant_id).unwrap().oldest_seq();
        assert!(oldest_after_resume.is_none_or(|oldest| oldest > target_receipt_seq));
    }
}

// HA configuration tests run in the same libtest process. Supply their
// process state without mutating this process, then run the ordinary-oplog
// proof. Its six boundaries must not depend on a neighbour's HA environment.
#[test]
fn finalization_boundary_proof_after_ha_environment() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "index::manager::tests::finalization_crash_boundaries_recover_without_early_success",
            "--nocapture",
        ])
        .env("FLAPJACK_HA_S3_LOG", "1")
        .env("FLAPJACK_OPLOG_RETENTION", "100000")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "HA neighbour contaminated finalization proof:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(write_queue_commit_failure_hook)]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn finalization_crash_boundaries_recover_without_early_success() {
    // This is the ordinary-oplog proof. HA tests change process environment
    // under a different serial group; own this mode before any worker starts.
    const CASE: &str =
        "index::manager::tests::finalization_crash_boundaries_recover_without_early_success";
    if std::env::var("FLAPJACK_TEST_ISOLATED_CASE").as_deref() != Ok(CASE) {
        let started = std::time::Instant::now();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE, "--nocapture"])
            .env("FLAPJACK_TEST_ISOLATED_CASE", CASE)
            .env("FLAPJACK_HA_S3_LOG", "0")
            .env("FLAPJACK_OPLOG_RETENTION", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated proof failed: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"),
            "isolated proof must execute exactly one test: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        println!(
            "{CASE} isolated proof elapsed {:.3} s",
            started.elapsed().as_secs_f64()
        );
        return;
    }

    let _retention_guard = TestEnvVarGuard::set("FLAPJACK_OPLOG_RETENTION", "0");
    let covered_boundaries = finalization_boundary_specs();
    assert_eq!(covered_boundaries.len(), 6, "six boundaries enumerated");

    for spec in covered_boundaries {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = format!("finalization_boundary_{}", spec.name);
        let run = create_failed_boundary_run(&temp_dir, &tenant_id, spec).await;
        assert_failed_boundary_storage(&temp_dir, &tenant_id, spec, &run);
        assert_failed_boundary_refuses_writes(&temp_dir, &tenant_id, spec, &run.manager).await;
        run.manager.unload(&tenant_id).unwrap();
        drop(run.manager);
        assert_boundary_recovered(&temp_dir, &tenant_id, spec, run.target_receipt_seq).await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(write_queue_commit_failure_hook)]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn primary_b6_retry_preserves_committed_conflict_tuple() {
    let _retention_guard = TestEnvVarGuard::set("FLAPJACK_OPLOG_RETENTION", "0");
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "primary_b6_retry";
    let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
    manager.create_tenant(tenant_id).unwrap();

    let _fault = crate::index::write_queue::fail_next_finalization_for_test(
        tenant_id,
        FinalizationFaultPoint::AfterOplogTruncationBeforeAdmissionAck,
    );
    let task = manager
        .admit_documents_durable(
            tenant_id,
            vec![write_queue_test_document(
                "primary-boundary",
                "committed before acknowledgement",
            )],
        )
        .unwrap();
    assert!(manager.wait_for_write_durable(&task.id).await.is_err());

    let committed_version = manager
        .get_object_version(tenant_id, "primary-boundary")
        .unwrap()
        .expect("B6 must commit the primary version before failing");
    let tenant_path = temp_dir.path().join(tenant_id);
    assert!(
        crate::index::version_store::VersionStore::open(&tenant_path)
            .unwrap()
            .contains_finalized_task(&task.id)
            .unwrap(),
        "B6 must retain durable task evidence until admission reconciliation"
    );
    assert_eq!(manager.tenant_doc_count(tenant_id), Some(0));
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 1);
    std::thread::sleep(Duration::from_millis(2));

    manager.unload(&tenant_id.to_string()).unwrap();
    drop(manager);
    let restarted = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
    restarted.get_or_load(tenant_id).unwrap();

    assert_eq!(restarted.tenant_doc_count(tenant_id), Some(1));
    assert_eq!(
        restarted
            .get_object_version(tenant_id, "primary-boundary")
            .unwrap(),
        Some(committed_version),
        "replaying the same admitted primary write must not mint a new conflict tuple"
    );
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 0);
    assert!(
        !crate::index::version_store::VersionStore::open(&tenant_path)
            .unwrap()
            .contains_finalized_task(&task.id)
            .unwrap(),
        "reconciliation must reclaim transient finalized-task evidence"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn successful_finalization_prunes_transient_task_evidence() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "finalized_task_evidence_cleanup";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let task = manager
        .admit_documents_durable(
            tenant_id,
            vec![write_queue_test_document("cleanup", "success")],
        )
        .unwrap();

    manager.wait_for_write_durable(&task.id).await.unwrap();

    let store =
        crate::index::version_store::VersionStore::open(&temp_dir.path().join(tenant_id)).unwrap();
    assert!(!store.contains_finalized_task(&task.id).unwrap());
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 0);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(flapjack_write_durable_timeout_env)]
async fn post_commit_finalization_failure_keeps_admission_and_never_succeeds_task() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "failed_post_commit_finalization";
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    let tenant_path = temp_dir.path().join(tenant_id);
    let committed_seq_path = tenant_path.join("committed_seq");
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
    assert!(std::fs::symlink_metadata(&committed_seq_path)
        .unwrap()
        .file_type()
        .is_file());
    std::fs::remove_file(&committed_seq_path).unwrap();
    std::fs::create_dir(&committed_seq_path).unwrap();

    let task = manager
        .admit_documents_durable(
            tenant_id,
            vec![write_queue_test_document(
                "committed_without_ack",
                "sidecar failure after Tantivy commit",
            )],
        )
        .unwrap();
    let durable_result = manager.wait_for_write_durable(&task.id).await;

    assert!(
        durable_result.is_err(),
        "a committed_seq publication failure must reach the durable caller"
    );
    assert!(
        matches!(
            manager.get_task(&task.id).map(|task| task.status),
            Ok(TaskStatus::Failed(_))
        ),
        "partial finalization must never acknowledge the task as Succeeded"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        1,
        "partial finalization must retain the admission record for recovery"
    );
    assert_eq!(
        manager.tenant_doc_count(tenant_id),
        Some(0),
        "search publication must wait until durable finalization completes"
    );
    assert_eq!(
        crate::index::version_store::VersionStore::open(&tenant_path)
            .unwrap()
            .get("committed_without_ack")
            .unwrap()
            .map(|record| record.oplog_seq),
        Some(1),
        "the version transaction must complete before the injected sidecar failure"
    );

    let poisoned_tail = oplog.current_seq();
    let append_result = manager
        .append_oplog(
            tenant_id,
            "settings",
            serde_json::json!({"searchableAttributes": ["title"]}),
        )
        .await;
    assert!(
        append_result.is_err(),
        "poisoned finalization must reject taskless publication"
    );
    assert_eq!(
        oplog.current_seq(),
        poisoned_tail,
        "post-Tantivy publication failure must block taskless finalization until recovery"
    );
}

#[cfg(unix)]
/// TODO: Document legacy_compact_admission_cleanup_failure_does_not_report_success.
#[tokio::test(flavor = "current_thread")]
async fn legacy_compact_admission_cleanup_failure_does_not_report_success() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "compact_cleanup_failure";
    let initial_manager = IndexManager::new(temp_dir.path());
    initial_manager.create_tenant(tenant_id).unwrap();
    drop(initial_manager);

    let task_id = format!("task_{tenant_id}_legacy_compact");
    let numeric_id = 42;
    let store = WriteAdmissionStore::open(temp_dir.path(), tenant_id).unwrap();
    store
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant_id),
            task_id.clone(),
            numeric_id,
            0,
            vec![WriteAction::Compact],
        ))
        .unwrap();
    let admission_dir = temp_dir.path().join(tenant_id).join("write_admission");
    assert_eq!(tenant_admission_record_count(temp_dir.path(), tenant_id), 1);
    std::fs::set_permissions(&admission_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

    let restarted = IndexManager::new(temp_dir.path());
    let result = restarted.get_or_load(tenant_id);
    std::fs::set_permissions(&admission_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        result.is_err(),
        "cleanup failure during legacy compact replay must fail tenant open instead of reporting success"
    );
    let status = restarted.get_task(&task_id).unwrap().status;
    assert!(
        matches!(status, TaskStatus::Failed(_)),
        "cleanup failure after legacy compact replay must fail the task instead of reporting success; got {status:?}"
    );
    assert_eq!(
        restarted.get_task(&numeric_id.to_string()).unwrap().id,
        task_id,
        "failed legacy compact task must keep its numeric alias inspectable"
    );
    assert_eq!(
        tenant_admission_record_count(temp_dir.path(), tenant_id),
        1,
        "failed legacy compact cleanup must leave the replayable compact record for restart handling"
    );
}

/// TODO: Document recovery_phase_helpers_are_callable.
#[tokio::test]
async fn recovery_phase_helpers_are_callable() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant("recovery_helpers").unwrap();

    let tenant_path = temp_dir.path().join("recovery_helpers");
    let oplog = manager.get_or_create_oplog("recovery_helpers").unwrap();
    let ops = oplog.read_since(0).unwrap();
    let index = manager.get_or_load("recovery_helpers").unwrap();

    manager
        .replay_config_ops("recovery_helpers", &tenant_path, &ops)
        .unwrap();
    let settings = manager
        .load_settings_after_config("recovery_helpers", &tenant_path)
        .unwrap();
    manager
        .recover_document_ops(
            super::recovery::RecoveryDocumentContext {
                tenant_id: "recovery_helpers",
                index: &index,
                tenant_path: &tenant_path,
                seq_window: super::recovery::RecoverySeqWindow {
                    committed_seq: 0,
                    final_seq: ops.last().map(|entry| entry.seq).unwrap_or(0),
                    #[cfg(feature = "s3-snapshots")]
                    row_count: ops.len(),
                },
                settings: settings.as_ref(),
            },
            &ops,
        )
        .unwrap();
    #[cfg(feature = "vector-search")]
    manager.rebuild_vector_index("recovery_helpers", &tenant_path, &ops);
}

/// TODO: Document replay_config_ops_surfaces_settings_write_failures.
#[tokio::test]
async fn replay_config_ops_surfaces_settings_write_failures() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_path = temp_dir.path().join("missing_recovery_settings_path");

    let oplog_dir = temp_dir.path().join("replay_config_ops_oplog");
    let oplog = OpLog::open(&oplog_dir, "missing_recovery_settings_path", "test_node").unwrap();
    oplog
        .append(
            "settings",
            serde_json::json!({
                "searchableAttributes": ["title"]
            }),
            crate::index::oplog::AppendDurability::Synced,
        )
        .unwrap();
    let ops = oplog.read_since(0).unwrap();

    let result = manager.replay_config_ops("missing_recovery_settings_path", &tenant_path, &ops);
    assert!(
        result.is_err(),
        "settings replay should fail when tenant path does not exist"
    );
}

#[test]
fn metadata_oplog_classification_has_one_immediate_commit_owner() {
    for op_type in [
        "settings",
        "save_synonym",
        "save_synonyms",
        "delete_synonym",
        "clear_synonyms",
        "save_rule",
        "save_rules",
        "delete_rule",
        "clear_rules",
        "clear_index",
        "move_index",
        "copy_index",
    ] {
        assert!(
            is_immediately_committed_op(op_type),
            "{op_type} must use immediate durable publication"
        );
    }

    for op_type in ["upsert", "delete", "compact", "unknown"] {
        assert!(
            !is_immediately_committed_op(op_type),
            "{op_type} must remain on the document/buffered path"
        );
    }
}

#[tokio::test]
async fn metadata_oplog_appends_are_synced_and_advance_their_own_sequence() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "metadata_committed_seq";
    let tenant_path = temp_dir.path().join(tenant_id);
    manager.create_tenant(tenant_id).unwrap();

    for (op_type, payload) in [
        (
            "settings",
            serde_json::json!({"searchableAttributes": ["title"]}),
        ),
        ("save_synonym", serde_json::json!({"objectID": "syn_1"})),
        ("save_synonyms", serde_json::json!({"synonyms": []})),
        ("delete_synonym", serde_json::json!({"objectID": "syn_1"})),
        ("clear_synonyms", serde_json::json!({})),
        ("save_rule", serde_json::json!({"objectID": "rule_1"})),
        ("save_rules", serde_json::json!({"rules": []})),
        ("delete_rule", serde_json::json!({"objectID": "rule_1"})),
        ("clear_rules", serde_json::json!({})),
        ("clear_index", serde_json::json!({})),
        ("move_index", serde_json::json!({})),
        ("copy_index", serde_json::json!({})),
    ] {
        manager
            .append_oplog(tenant_id, op_type, payload)
            .await
            .unwrap();
        let current_seq = manager
            .get_or_create_oplog_result(tenant_id)
            .unwrap()
            .current_seq();
        assert_eq!(
            crate::index::oplog::read_committed_seq(&tenant_path),
            current_seq,
            "{op_type} must advance committed_seq to its own appended sequence"
        );
    }

    manager
        .append_oplog(
            tenant_id,
            "upsert",
            serde_json::json!({"objectID": "buffered-document"}),
        )
        .await
        .unwrap();
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
    assert_eq!(oplog.current_seq(), 13);
    assert_eq!(
        crate::index::oplog::read_committed_seq(&tenant_path),
        12,
        "document operations must remain buffered and unpublished by this path"
    );
}

#[tokio::test]
async fn metadata_oplog_every_immediate_operation_uses_synced_append() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());

    for (ordinal, op_type) in [
        "settings",
        "save_synonym",
        "save_synonyms",
        "delete_synonym",
        "clear_synonyms",
        "save_rule",
        "save_rules",
        "delete_rule",
        "clear_rules",
        "clear_index",
        "move_index",
        "copy_index",
    ]
    .into_iter()
    .enumerate()
    {
        let tenant_id = format!("metadata_synced_{ordinal}_{op_type}");
        manager.create_tenant(&tenant_id).unwrap();
        let fault = crate::index::write_queue::fail_next_finalization_for_test(
            &tenant_id,
            FinalizationFaultPoint::BeforeTasklessOplogRowSync,
        );

        let result = manager
            .append_oplog(&tenant_id, op_type, serde_json::json!({}))
            .await;

        assert!(
            result.is_err(),
            "{op_type} must reach the synced fault seam"
        );
        assert!(
            fault.was_triggered(),
            "{op_type} must consume the synced fault"
        );
        let oplog = manager.get_or_create_oplog_result(&tenant_id).unwrap();
        assert_eq!(
            oplog.current_seq(),
            0,
            "{op_type} must roll back its failed row"
        );
        assert_eq!(
            crate::index::oplog::read_committed_seq(&temp_dir.path().join(&tenant_id)),
            0,
            "{op_type} must preserve the prior watermark"
        );
    }
}

#[tokio::test]
async fn metadata_oplog_invalid_tenant_acquisition_is_not_cached_or_reported_as_success() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "../metadata_invalid_tenant";

    let result = manager
        .append_oplog(tenant_id, "settings", serde_json::json!({}))
        .await;

    assert!(result.is_err());
    assert!(!manager.oplogs.contains_key(tenant_id));
    assert!(manager.get_oplog(tenant_id).is_none());
}

#[tokio::test]
async fn metadata_oplog_unopenable_acquisition_is_not_cached_or_reported_as_success() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "metadata_unopenable_oplog";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    std::fs::write(tenant_path.join("oplog"), b"not a directory").unwrap();

    let result = manager
        .append_oplog(tenant_id, "settings", serde_json::json!({}))
        .await;

    assert!(result.is_err());
    assert!(!manager.oplogs.contains_key(tenant_id));
    assert!(manager.get_oplog(tenant_id).is_none());
}

#[tokio::test]
async fn metadata_oplog_poisoned_finalization_returns_error_without_changing_tail_or_watermark() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "metadata_poisoned_finalization";
    let tenant_path = temp_dir.path().join(tenant_id);
    manager.create_tenant(tenant_id).unwrap();
    manager
        .append_oplog(tenant_id, "settings", serde_json::json!({"seed": true}))
        .await
        .unwrap();
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
    let prior_tail = oplog.current_seq();
    let prior_watermark = std::fs::read(tenant_path.join("committed_seq")).unwrap();
    drop(oplog.acquire_finalization().await.unwrap());

    let result = manager
        .append_oplog(tenant_id, "settings", serde_json::json!({"failed": true}))
        .await;

    assert!(result.is_err());
    assert_eq!(oplog.current_seq(), prior_tail);
    assert_eq!(
        std::fs::read(tenant_path.join("committed_seq")).unwrap(),
        prior_watermark
    );
}

#[tokio::test]
async fn metadata_oplog_synced_append_failure_restores_prior_suffix_and_watermark() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "metadata_synced_append_rollback";
    let tenant_path = temp_dir.path().join(tenant_id);
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    manager
        .append_oplog(tenant_id, "settings", serde_json::json!({"seed": true}))
        .await
        .unwrap();
    let prior_watermark = std::fs::read(tenant_path.join("committed_seq")).unwrap();
    let fault = crate::index::write_queue::fail_next_finalization_for_test(
        tenant_id,
        FinalizationFaultPoint::BeforeTasklessOplogRowSync,
    );

    let result = manager
        .append_oplog(tenant_id, "save_rule", serde_json::json!({"failed": true}))
        .await;

    assert!(result.is_err());
    assert!(fault.was_triggered());
    assert_eq!(
        std::fs::read(tenant_path.join("committed_seq")).unwrap(),
        prior_watermark
    );
    drop(manager);

    let reopened = IndexManager::new(temp_dir.path());
    let oplog = reopened.get_or_create_oplog_result(tenant_id).unwrap();
    assert_eq!(oplog.current_seq(), 1);
    assert_eq!(oplog.read_since(0).unwrap().len(), 1);
    assert_eq!(oplog.committed_seq().unwrap(), Some(1));
}

async fn assert_metadata_oplog_rejects_invalid_watermark(
    tenant_id: &str,
    invalid_watermark: &[u8],
) {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_path = temp_dir.path().join(tenant_id);
    manager.create_tenant(tenant_id).unwrap();
    manager
        .append_oplog(tenant_id, "settings", serde_json::json!({"seed": true}))
        .await
        .unwrap();
    let watermark_path = tenant_path.join("committed_seq");
    std::fs::write(&watermark_path, invalid_watermark).unwrap();

    let result = manager
        .append_oplog(
            tenant_id,
            "save_synonym",
            serde_json::json!({"failed": true}),
        )
        .await;

    assert!(result.is_err());
    assert_eq!(std::fs::read(&watermark_path).unwrap(), invalid_watermark);
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
    assert_eq!(
        oplog.current_seq(),
        2,
        "the synced row precedes watermark validation"
    );
    assert_eq!(oplog.read_since(0).unwrap().len(), 2);
}

#[tokio::test]
async fn metadata_oplog_malformed_watermark_is_preserved_and_returns_error() {
    assert_metadata_oplog_rejects_invalid_watermark(
        "metadata_malformed_watermark",
        b"not-a-sequence\n",
    )
    .await;
}

#[tokio::test]
async fn metadata_oplog_watermark_beyond_tail_is_preserved_and_returns_error() {
    assert_metadata_oplog_rejects_invalid_watermark("metadata_watermark_beyond_tail", b"99").await;
}

#[tokio::test]
async fn metadata_oplog_pre_watermark_fault_leaves_durable_row_unpublished() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "metadata_pre_watermark_fault";
    let tenant_path = temp_dir.path().join(tenant_id);
    manager.create_tenant(tenant_id).unwrap();
    manager
        .append_oplog(tenant_id, "settings", serde_json::json!({"seed": true}))
        .await
        .unwrap();
    let prior_watermark = std::fs::read(tenant_path.join("committed_seq")).unwrap();
    let fault = crate::index::write_queue::fail_next_finalization_for_test(
        tenant_id,
        FinalizationFaultPoint::BeforeCommittedSeqPublication,
    );

    let result = manager
        .append_oplog(tenant_id, "save_rule", serde_json::json!({"failed": true}))
        .await;

    assert!(result.is_err());
    assert!(fault.was_triggered());
    assert_eq!(
        std::fs::read(tenant_path.join("committed_seq")).unwrap(),
        prior_watermark
    );
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
    assert_eq!(oplog.current_seq(), 2);
    assert_eq!(oplog.read_since(1).unwrap().len(), 1);
    assert_eq!(oplog.committed_seq().unwrap(), Some(1));
}

#[tokio::test]
async fn stopped_batch_cleanup_retracts_every_uncommitted_task_before_unblocking() {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let tenant_id = "stopped_batch_cleanup";
    let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
    manager.create_tenant(tenant_id).unwrap();
    let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();

    let permit = oplog.acquire_finalization().await.unwrap();
    oplog
        .append_operations_for_task(
            "task_stopped_batch_cleanup_one",
            vec![crate::index::oplog::OpLogOperation::local(
                "upsert",
                serde_json::json!({"body": {"_id": "one"}}),
            )],
        )
        .unwrap();
    oplog
        .append_operations_for_task(
            "task_stopped_batch_cleanup_two",
            vec![crate::index::oplog::OpLogOperation::local(
                "upsert",
                serde_json::json!({"body": {"_id": "two"}}),
            )],
        )
        .unwrap();
    drop(permit);

    manager
        .compensate_stopped_uncommitted_task(tenant_id, "task_stopped_batch_cleanup_one")
        .unwrap();

    assert!(oplog.read_since(0).unwrap().is_empty());
    let mut ordinary = oplog.acquire_finalization().await.unwrap();
    ordinary.mark_safe();
}

/// TODO: Document read_committed_seq_does_not_require_tenant_load.
#[tokio::test]
async fn read_committed_seq_does_not_require_tenant_load() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_path = temp_dir.path().join("persisted_seq_only");
    std::fs::create_dir_all(&tenant_path).unwrap();
    crate::index::oplog::write_committed_seq(&tenant_path, 17).unwrap();

    assert!(
        manager.loaded.get("persisted_seq_only").is_none(),
        "test precondition: tenant must not be loaded"
    );

    let committed_seq = crate::index::oplog::read_committed_seq(&tenant_path);
    assert_eq!(committed_seq, 17);

    assert!(
        manager.loaded.get("persisted_seq_only").is_none(),
        "reading committed_seq from disk must not load tenant into memory"
    );
}

/// TODO: Document setup_tenant_with_pending_document_recovery.
fn setup_tenant_with_pending_document_recovery(base_path: &Path, tenant_id: &str) {
    let tenant_path = base_path.join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();

    let schema = crate::index::schema::Schema::builder().build();
    let _ = crate::index::Index::create(&tenant_path, schema).unwrap();

    crate::index::settings::IndexSettings::default()
        .save(tenant_path.join("settings.json"))
        .unwrap();

    let oplog_dir = tenant_path.join("oplog");
    let oplog = OpLog::open(&oplog_dir, tenant_id, "test_node").unwrap();
    oplog
        .append(
            "upsert",
            serde_json::json!({
                "objectID": "doc1",
                "body": {
                    "objectID": "doc1",
                    "title": "Concurrent recovery fixture"
                }
            }),
            crate::index::oplog::AppendDurability::Buffered,
        )
        .unwrap();

    std::fs::write(tenant_path.join("committed_seq"), "0").unwrap();
}

/// TODO: Document get_or_load_serializes_concurrent_recovery_for_same_tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_or_load_serializes_concurrent_recovery_for_same_tenant() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "concurrent_recovery";
    setup_tenant_with_pending_document_recovery(temp_dir.path(), tenant_id);

    let manager = IndexManager::new(temp_dir.path());
    let barrier = Arc::new(std::sync::Barrier::new(5));
    let mut handles = Vec::new();

    for _ in 0..4 {
        let manager = Arc::clone(&manager);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::task::spawn_blocking(move || {
            barrier.wait();
            manager.get_or_load(tenant_id).map(|index| {
                let reader = index.reader();
                reader.searcher().num_docs()
            })
        }));
    }

    barrier.wait();

    for handle in handles {
        let load_result = handle.await.unwrap();
        assert!(
            load_result.is_ok(),
            "concurrent get_or_load should not race recovery: {:?}",
            load_result
        );
        assert_eq!(load_result.unwrap(), 1);
    }

    assert_eq!(
        crate::index::oplog::read_committed_seq(&temp_dir.path().join(tenant_id)),
        1,
        "successful recovery should advance committed_seq exactly once"
    );
    assert_eq!(
        manager.loaded_count(),
        1,
        "tenant should only be loaded once"
    );
    assert!(
        manager.get_document(tenant_id, "doc1").unwrap().is_some(),
        "recovered document should remain queryable after concurrent loads"
    );
}

/// TODO: Document build_effective_search_params_errors_on_invalid_generated_facet_filter.
#[test]
fn build_effective_search_params_errors_on_invalid_generated_facet_filter() {
    let configured_settings =
        crate::index::settings::IndexSettings::default_with_facets(vec!["genre".to_string()]);
    let effects = RuleEffects {
        generated_facet_filters: vec![GeneratedFacetFilter {
            expression: "genre:".to_string(),
            disjunctive: false,
        }],
        ..Default::default()
    };

    let result = build_effective_search_params(&SearchParamsInput {
        request_filter: None,
        request_limit: 10,
        request_offset: 0,
        request_restrict_searchable_attrs: None,
        request_optional_filter_specs: None,
        sum_or_filters_scores: false,
        exact_on_single_word_query_override: None,
        disable_exact_on_attributes_override: None,
        configured_settings: Some(&configured_settings),
        rule_effects: Some(&effects),
        hits_per_page_cap: None,
    });
    assert!(result.is_err());
    let err = result.err().unwrap().to_string();
    assert!(err.contains("Invalid generated automatic facet filter expression"));
}

/// TODO: Document build_effective_search_params_ignores_generated_optional_facet_filter_without_faceting.
#[test]
fn build_effective_search_params_ignores_generated_optional_facet_filter_without_faceting() {
    let configured_settings =
        crate::index::settings::IndexSettings::default_with_facets(vec!["brand".to_string()]);
    let effects = RuleEffects {
        generated_optional_facet_filters: vec![("genre".to_string(), "comedy".to_string(), 42)],
        ..Default::default()
    };

    let result = build_effective_search_params(&SearchParamsInput {
        request_filter: None,
        request_limit: 10,
        request_offset: 0,
        request_restrict_searchable_attrs: None,
        request_optional_filter_specs: None,
        sum_or_filters_scores: false,
        exact_on_single_word_query_override: None,
        disable_exact_on_attributes_override: None,
        configured_settings: Some(&configured_settings),
        rule_effects: Some(&effects),
        hits_per_page_cap: None,
    })
    .expect("optional facet filters on non-faceted attributes should be ignored");

    assert!(
        result.optional_filter_specs.is_none(),
        "non-configured generated optional facet filters must not be appended"
    );
}

/// TODO: Document bm25_short_field_correction_factor_has_expected_directionality.
#[test]
fn bm25_short_field_correction_factor_has_expected_directionality() {
    let avg_doc_len_tokens = 4.0;

    let short_factor = bm25_short_field_correction_factor(2, avg_doc_len_tokens);
    let avg_factor = bm25_short_field_correction_factor(4, avg_doc_len_tokens);
    let long_factor = bm25_short_field_correction_factor(6, avg_doc_len_tokens);

    assert!(
        short_factor < 1.0,
        "short docs should be penalized when lowering b"
    );
    assert!(
        (avg_factor - 1.0).abs() < 1e-6,
        "avg-length docs should keep nearly identical score"
    );
    assert!(
        long_factor > 1.0,
        "long docs should be boosted when lowering b"
    );
}

#[test]
fn typo_distance_strict_disables_prefix_shortcut_when_not_allowed() {
    assert_eq!(
        typo_distance_strict("red", "redness", true),
        0,
        "allow_prefix=true should keep existing prefix-as-zero behavior"
    );
    assert!(
        typo_distance_strict("red", "redness", false) > 0,
        "allow_prefix=false must not treat prefix-only matches as distance 0"
    );
}

/// TODO: Document compute_best_attribute_index_respects_prefix_eligibility.
#[test]
fn compute_best_attribute_index_respects_prefix_eligibility() {
    let query_terms = vec!["red".to_string(), "shoe".to_string()];
    let prefix_eligible = vec![false, true]; // prefixLast for "red shoe"
    let tokens_by_path = vec![
        (0usize, vec!["redness".to_string()]),
        (1usize, vec!["shoe".to_string()]),
    ];

    assert_eq!(
        compute_best_attribute_index(
            &query_terms,
            &tokens_by_path,
            &AttributeRankingConfig {
                prefix_eligible: &prefix_eligible,
                min_word_size_for_1_typo: 4,
                min_word_size_for_2_typos: 8,
                attribute_criteria_computed_by_min_proximity: false,
                min_proximity: 1,
                unordered_path_indexes: &std::collections::HashSet::new(),
            },
        ),
        1,
        "Non-prefix term 'red' should not match title token 'redness' under prefixLast"
    );
}

#[test]
fn compute_typo_bucket_rejects_short_word_typos() {
    let query_terms = vec!["cat".to_string()];
    let doc_tokens = vec!["cut".to_string()];
    let prefix_eligible = vec![false];

    assert_eq!(
        compute_typo_bucket_from_tokens(&query_terms, &doc_tokens, &prefix_eligible, 4, 8),
        3,
        "Length-3 terms must not be treated as typo-tolerant matches in bucket recomputation"
    );
}

/// TODO: Document compute_best_attribute_index_rejects_short_word_typos.
#[test]
fn compute_best_attribute_index_rejects_short_word_typos() {
    let query_terms = vec!["cat".to_string()];
    let prefix_eligible = vec![false];
    let tokens_by_path = vec![
        (0usize, vec!["cut".to_string()]),
        (1usize, vec!["cat".to_string()]),
    ];

    assert_eq!(
        compute_best_attribute_index(
            &query_terms,
            &tokens_by_path,
            &AttributeRankingConfig {
                prefix_eligible: &prefix_eligible,
                min_word_size_for_1_typo: 4,
                min_word_size_for_2_typos: 8,
                attribute_criteria_computed_by_min_proximity: false,
                min_proximity: 1,
                unordered_path_indexes: &std::collections::HashSet::new(),
            },
        ),
        1,
        "Length-3 term typo in higher-priority attribute must not outrank exact match in lower attribute"
    );
}

/// TODO: Document compute_best_attribute_index_preserves_unordered_attribute_priority.
#[test]
fn compute_best_attribute_index_preserves_unordered_attribute_priority() {
    let query_terms = vec!["apple".to_string()];
    let prefix_eligible = vec![false];
    let unordered_path_indexes = std::collections::HashSet::from([1usize, 2usize]);
    let tokens_by_path = vec![
        // Matching unordered path should keep its configured attribute priority.
        (2usize, vec!["apple".to_string()]),
        (3usize, vec!["apple".to_string()]),
    ];

    assert_eq!(
        compute_best_attribute_index(
            &query_terms,
            &tokens_by_path,
            &AttributeRankingConfig {
                prefix_eligible: &prefix_eligible,
                min_word_size_for_1_typo: 4,
                min_word_size_for_2_typos: 8,
                attribute_criteria_computed_by_min_proximity: false,
                min_proximity: 1,
                unordered_path_indexes: &unordered_path_indexes,
            },
        ),
        2,
        "unordered() must not rewrite attribute priority to the first unordered slot"
    );
}

/// TODO: Document compute_best_attribute_by_proximity_single_term_preserves_raw_attribute_priority.
#[test]
fn compute_best_attribute_by_proximity_single_term_preserves_raw_attribute_priority() {
    let query_terms = vec!["apple".to_string()];
    let prefix_eligible = vec![false];
    let unordered_path_indexes = std::collections::HashSet::from([1usize, 4usize]);
    let tokens_by_path = vec![
        // Matching unordered path should keep path index 4, not normalize to 1.
        (4usize, vec!["apple".to_string()]),
        (6usize, vec!["apple".to_string()]),
    ];

    assert_eq!(
        compute_best_attribute_by_proximity(
            &query_terms,
            &tokens_by_path,
            &prefix_eligible,
            1,
            &unordered_path_indexes,
        ),
        4,
        "single-term min-proximity attribute criterion must preserve unordered attribute priority"
    );
}

/// TODO: Document compute_best_attribute_by_proximity_unordered_paths_ignore_position_penalty.
#[test]
fn compute_best_attribute_by_proximity_unordered_paths_ignore_position_penalty() {
    let query_terms = vec!["hello".to_string(), "world".to_string()];
    let prefix_eligible = vec![false, false];
    let unordered_path_indexes = std::collections::HashSet::from([0usize]);
    let tokens_by_path = vec![
        // Earlier unordered attribute should tie at neutral min-proximity even with a gap.
        (
            0usize,
            vec![
                "hello".to_string(),
                "alpha".to_string(),
                "world".to_string(),
            ],
        ),
        // Later ordered attribute has better literal proximity but lower attribute priority.
        (1usize, vec!["hello".to_string(), "world".to_string()]),
    ];

    assert_eq!(
        compute_best_attribute_by_proximity(
            &query_terms,
            &tokens_by_path,
            &prefix_eligible,
            1,
            &unordered_path_indexes,
        ),
        0,
        "unordered() should neutralize position penalty when attribute criteria are computed by min proximity"
    );
}

/// TODO: Document searchable_attribute_duplicate_entries_do_not_change_unique_rank_weights.
#[test]
fn searchable_attribute_duplicate_entries_do_not_change_unique_rank_weights() {
    fn weight_for_path(paths: &[String], weights: &[f32], target: &str) -> f32 {
        let path_index = paths
            .iter()
            .position(|path| path == target)
            .expect("expected path in weighted searchable paths");
        weights[path_index]
    }

    let all_searchable_paths = vec![
        "title".to_string(),
        "subtitle".to_string(),
        "body".to_string(),
    ];
    let unique_config = vec!["title".to_string(), "body".to_string()];
    let duplicate_config = vec!["title".to_string(), "title".to_string(), "body".to_string()];

    let (unique_paths, unique_weights) = super::search_phases::build_searchable_paths_with_weights(
        &all_searchable_paths,
        Some(unique_config.as_slice()),
    );
    let (duplicate_paths, duplicate_weights) =
        super::search_phases::build_searchable_paths_with_weights(
            &all_searchable_paths,
            Some(duplicate_config.as_slice()),
        );

    let unique_body_weight = weight_for_path(&unique_paths, &unique_weights, "body");
    let duplicate_body_weight = weight_for_path(&duplicate_paths, &duplicate_weights, "body");

    assert!(
        (unique_body_weight - duplicate_body_weight).abs() < f32::EPSILON,
        "duplicate configured attributes must not consume rank slots and demote later fields"
    );
}

fn make_optional_filter_test_doc(id: &str, brand: &str, color: &str) -> Document {
    let mut fields = HashMap::new();
    fields.insert("brand".to_string(), FieldValue::Text(brand.to_string()));
    fields.insert("color".to_string(), FieldValue::Text(color.to_string()));
    Document {
        id: id.to_string(),
        fields,
    }
}

#[test]
fn optional_filter_score_max_per_group_default() {
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![
        vec![
            ("brand".to_string(), "Apple".to_string(), 2.0),
            ("color".to_string(), "Red".to_string(), 2.0),
        ],
        vec![("color".to_string(), "Green".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(score, 2.0);
}

#[test]
fn optional_filter_score_max_per_group_other_doc() {
    let doc = make_optional_filter_test_doc("d2", "Samsung", "Green");
    let groups = vec![
        vec![
            ("brand".to_string(), "Apple".to_string(), 2.0),
            ("color".to_string(), "Red".to_string(), 2.0),
        ],
        vec![("color".to_string(), "Green".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(score, 3.0);
}

#[test]
fn optional_filter_score_sum_mode() {
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![
        vec![
            ("brand".to_string(), "Apple".to_string(), 2.0),
            ("color".to_string(), "Red".to_string(), 2.0),
        ],
        vec![("color".to_string(), "Green".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, true);
    assert_eq!(score, 4.0);
}

#[test]
fn optional_filter_score_sum_mode_other_doc() {
    let doc = make_optional_filter_test_doc("d2", "Samsung", "Green");
    let groups = vec![
        vec![
            ("brand".to_string(), "Apple".to_string(), 2.0),
            ("color".to_string(), "Red".to_string(), 2.0),
        ],
        vec![("color".to_string(), "Green".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, true);
    assert_eq!(score, 3.0);
}

#[test]
fn optional_filter_score_no_match() {
    let doc = make_optional_filter_test_doc("d3", "Nokia", "Blue");
    let groups = vec![
        vec![
            ("brand".to_string(), "Apple".to_string(), 2.0),
            ("color".to_string(), "Red".to_string(), 2.0),
        ],
        vec![("color".to_string(), "Green".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(score, 0.0);
}

#[test]
fn optional_filter_score_case_insensitive() {
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![vec![("brand".to_string(), "apple".to_string(), 2.0)]];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(score, 2.0);
}

#[test]
fn optional_filter_score_negative_not_clamped_to_zero() {
    // A group where the only matching filter has a negative score (e.g., from `-brand:Apple`)
    // Default (max-per-group) mode must NOT clamp negative scores to 0.0.
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![vec![("brand".to_string(), "Apple".to_string(), -1.0)]];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(
        score, -1.0,
        "negative score must not be clamped to 0.0 in max-per-group mode"
    );
}

#[test]
fn optional_filter_score_negative_in_sum_mode() {
    // Sum mode: negative scores should contribute negative values.
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![
        vec![("brand".to_string(), "Apple".to_string(), -1.0)],
        vec![("color".to_string(), "Red".to_string(), 3.0)],
    ];
    let score = compute_optional_filter_score(&doc, &groups, true);
    assert_eq!(score, 2.0, "sum mode: -1.0 + 3.0 = 2.0");
}

#[test]
fn optional_filter_score_negative_mixed_group() {
    // Group with both positive and negative matching filters: max should pick the highest.
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![vec![
        ("brand".to_string(), "Apple".to_string(), -2.0),
        ("color".to_string(), "Red".to_string(), 3.0),
    ]];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(score, 3.0, "max of -2.0 and 3.0 should be 3.0");
}

#[test]
fn optional_filter_score_no_match_group_contributes_zero() {
    // A group with no matching filters should contribute 0.0, not affect total.
    let doc = make_optional_filter_test_doc("d1", "Apple", "Red");
    let groups = vec![
        vec![("brand".to_string(), "Samsung".to_string(), 5.0)], // no match
        vec![("color".to_string(), "Red".to_string(), 2.0)],     // matches
    ];
    let score = compute_optional_filter_score(&doc, &groups, false);
    assert_eq!(
        score, 2.0,
        "no-match group contributes 0.0, match group contributes 2.0"
    );
}

/// TODO: Document parse_custom_ranking_specs_ignores_unknown_entries_and_preserves_order.
#[test]
fn parse_custom_ranking_specs_ignores_unknown_entries_and_preserves_order() {
    let settings = IndexSettings {
        custom_ranking: Some(vec![
            "desc(priority)".to_string(),
            "unknown(field)".to_string(),
            "asc(name)".to_string(),
            "desc(created_at)".to_string(),
        ]),
        ..Default::default()
    };

    let specs = parse_custom_ranking_specs(Some(&settings));

    assert_eq!(specs.len(), 3, "only asc()/desc() entries should be kept");
    assert_eq!(specs[0].field, "priority");
    assert!(!specs[0].asc, "desc() must set asc=false");
    assert_eq!(specs[1].field, "name");
    assert!(specs[1].asc, "asc() must set asc=true");
    assert_eq!(
        specs[2].field, "created_at",
        "parser must preserve input ordering for stable ranking behavior"
    );
    assert!(!specs[2].asc);
}

/// TODO: Document extract_custom_ranking_value_handles_nested_numeric_text_and_missing_paths.
#[test]
fn extract_custom_ranking_value_handles_nested_numeric_text_and_missing_paths() {
    let document = Document {
        id: "d1".to_string(),
        fields: HashMap::from([
            (
                "meta".to_string(),
                FieldValue::Object(HashMap::from([
                    ("priority".to_string(), FieldValue::Text("42".to_string())),
                    ("score".to_string(), FieldValue::Float(9.5)),
                    ("label".to_string(), FieldValue::Text("XL".to_string())),
                ])),
            ),
            (
                "published_at".to_string(),
                FieldValue::Date(1_720_000_000_000),
            ),
        ]),
    };

    assert_eq!(
        extract_custom_ranking_value(&document, "meta.priority"),
        RankingSortValue::Integer(42),
        "numeric text must be parsed as integer for custom ranking comparisons"
    );
    assert_eq!(
        extract_custom_ranking_value(&document, "meta.score"),
        RankingSortValue::Float(9.5)
    );
    assert_eq!(
        extract_custom_ranking_value(&document, "meta.label"),
        RankingSortValue::Text("XL".to_string()),
        "non-numeric text must remain textual"
    );
    assert_eq!(
        extract_custom_ranking_value(&document, "published_at"),
        RankingSortValue::Integer(1_720_000_000_000),
        "dates are ranked as integer timestamps"
    );
    assert_eq!(
        extract_custom_ranking_value(&document, "meta.missing"),
        RankingSortValue::Missing
    );
    assert_eq!(
        extract_custom_ranking_value(&document, "missing.root"),
        RankingSortValue::Missing
    );
}

/// TODO: Document compare_custom_values_keeps_missing_values_last_for_asc_and_desc.
#[test]
fn compare_custom_values_keeps_missing_values_last_for_asc_and_desc() {
    let specs = vec![CustomRankingSpec {
        field: "priority".to_string(),
        asc: false,
    }];

    let missing = vec![RankingSortValue::Missing];
    let present = vec![RankingSortValue::Integer(10)];

    assert_eq!(
        compare_custom_values(&missing, &present, &specs),
        Ordering::Greater,
        "missing value must rank after present value even for desc()"
    );
    assert_eq!(
        compare_custom_values(&present, &missing, &specs),
        Ordering::Less,
        "present value must rank before missing value even for desc()"
    );

    let asc_specs = vec![CustomRankingSpec {
        field: "priority".to_string(),
        asc: true,
    }];
    assert_eq!(
        compare_custom_values(&missing, &present, &asc_specs),
        Ordering::Greater,
        "missing value must also rank after present value for asc()"
    );
}

/// TODO: Document optional_filter_path_matching_supports_nested_object_arrays_and_scalar_arrays.
#[test]
fn optional_filter_path_matching_supports_nested_object_arrays_and_scalar_arrays() {
    let document = Document {
        id: "d1".to_string(),
        fields: HashMap::from([
            (
                "variants".to_string(),
                FieldValue::Array(vec![
                    FieldValue::Object(HashMap::from([
                        ("color".to_string(), FieldValue::Text("Red".to_string())),
                        ("size".to_string(), FieldValue::Integer(42)),
                    ])),
                    FieldValue::Object(HashMap::from([(
                        "color".to_string(),
                        FieldValue::Text("Blue".to_string()),
                    )])),
                ]),
            ),
            (
                "tags".to_string(),
                FieldValue::Array(vec![
                    FieldValue::Text("Sale".to_string()),
                    FieldValue::Text("Featured".to_string()),
                ]),
            ),
        ]),
    };

    assert!(
        doc_matches_optional_filter_spec(&document, "variants.color", "blue"),
        "array-of-object traversal should match nested string values case-insensitively"
    );
    assert!(
        doc_matches_optional_filter_spec(&document, "variants.size", "42"),
        "numeric comparisons should parse string expected values"
    );
    assert!(
        doc_matches_optional_filter_spec(&document, "tags", "sale"),
        "direct array field path should recurse into scalar arrays"
    );
    assert!(
        !doc_matches_optional_filter_spec(&document, "variants.color", "green"),
        "non-existent optional filter values must not match"
    );
}

#[test]
fn count_matched_query_words_deduplicates_query_terms() {
    let query_terms = vec![
        "red".to_string(),
        "red".to_string(),
        "shoes".to_string(),
        "shoes".to_string(),
    ];
    let doc_tokens = vec!["red".to_string(), "shoes".to_string(), "sale".to_string()];

    assert_eq!(
        count_matched_query_words(&query_terms, &doc_tokens),
        2,
        "duplicate query terms should not inflate `words` ranking criterion"
    );
}

// --- Ranking criteria utility coverage (s40 test-audit, batch 2) ---

/// TODO: Document compare_ranking_sort_value_orders_same_type_correctly.
#[test]
fn compare_ranking_sort_value_orders_same_type_correctly() {
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Integer(10),
            &RankingSortValue::Integer(20)
        ),
        Ordering::Less
    );
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Float(std::f64::consts::PI),
            &RankingSortValue::Float(std::f64::consts::E)
        ),
        Ordering::Greater
    );
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Text("apple".to_string()),
            &RankingSortValue::Text("banana".to_string())
        ),
        Ordering::Less
    );
}

#[test]
fn compare_ranking_sort_value_missing_sorts_below_all_present() {
    assert_eq!(
        compare_ranking_sort_value(&RankingSortValue::Missing, &RankingSortValue::Integer(0)),
        Ordering::Less,
        "Missing must sort below Integer in raw value comparison"
    );
    assert_eq!(
        compare_ranking_sort_value(&RankingSortValue::Missing, &RankingSortValue::Missing),
        Ordering::Equal
    );
}

/// TODO: Document compare_ranking_sort_value_cross_type_ordering_is_deterministic.
#[test]
fn compare_ranking_sort_value_cross_type_ordering_is_deterministic() {
    // Numeric types compare by magnitude; text follows numbers.
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Integer(100),
            &RankingSortValue::Float(1.0)
        ),
        Ordering::Greater,
        "100 sorts after 1.0 regardless of the numeric representation"
    );
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Float(1.0),
            &RankingSortValue::Text("z".to_string())
        ),
        Ordering::Less,
        "Float sorts before Text in cross-type comparison"
    );
    assert_eq!(
        compare_ranking_sort_value(
            &RankingSortValue::Integer(100),
            &RankingSortValue::Text("a".to_string())
        ),
        Ordering::Less,
        "Integer sorts before Text in cross-type comparison"
    );
}

#[test]
fn min_distance_sorted_returns_minimum_gap_between_two_sorted_lists() {
    assert_eq!(
        min_distance_sorted(&[0, 5, 10], &[3, 7, 12]),
        2,
        "closest pair is (5,3) with distance 2"
    );
    assert_eq!(
        min_distance_sorted(&[0, 10], &[1, 11]),
        1,
        "adjacent positions yield distance 1"
    );
}

#[test]
fn min_distance_sorted_empty_input_returns_max() {
    assert_eq!(min_distance_sorted(&[], &[1, 2, 3]), u32::MAX);
    assert_eq!(min_distance_sorted(&[1], &[]), u32::MAX);
}

/// TODO: Document contains_contiguous_subsequence_detects_exact_window_matches.
#[test]
fn contains_contiguous_subsequence_detects_exact_window_matches() {
    let tokens: Vec<String> = vec!["the", "red", "fox", "jumps"]
        .into_iter()
        .map(String::from)
        .collect();

    assert!(contains_contiguous_subsequence(
        &tokens,
        &["red", "fox"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    ));
    assert!(!contains_contiguous_subsequence(
        &tokens,
        &["red", "jumps"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    ));
    assert!(
        !contains_contiguous_subsequence(&tokens, &[]),
        "empty subsequence should return false"
    );
}

#[test]
fn max_allowed_typos_for_term_len_respects_thresholds() {
    // Default Algolia thresholds: 1 typo at 4 chars, 2 typos at 8 chars
    assert_eq!(max_allowed_typos_for_term_len(3, 4, 8), 0);
    assert_eq!(max_allowed_typos_for_term_len(4, 4, 8), 1);
    assert_eq!(max_allowed_typos_for_term_len(7, 4, 8), 1);
    assert_eq!(max_allowed_typos_for_term_len(8, 4, 8), 2);
    assert_eq!(max_allowed_typos_for_term_len(20, 4, 8), 2);
}

#[test]
fn str_prefix_by_chars_handles_unicode_boundaries() {
    assert_eq!(str_prefix_by_chars("hello", 3), "hel");
    assert_eq!(str_prefix_by_chars("café", 3), "caf");
    assert_eq!(str_prefix_by_chars("日本語テスト", 2), "日本");
    assert_eq!(
        str_prefix_by_chars("hi", 10),
        "hi",
        "shorter than char_count returns full string"
    );
}

#[test]
fn typo_distance_distinguishes_exact_prefix_and_fuzzy() {
    assert_eq!(typo_distance_strict("red", "red", false), 0);
    assert_eq!(typo_distance_strict("red", "redwood", true), 0);
    assert_eq!(typo_distance_strict("red", "redwood", false), 4);
    assert_eq!(typo_distance_strict("red", "rod", true), 1);
    assert_eq!(typo_distance_strict("日本", "日本語", true), 0);
    assert_eq!(typo_distance_strict("", "red", true), usize::MAX);
}

/// TODO: Document find_term_positions_exact_vs_prefix_mode.
#[test]
fn find_term_positions_exact_vs_prefix_mode() {
    let tokens: Vec<String> = vec!["apple", "app", "application", "banana"]
        .into_iter()
        .map(String::from)
        .collect();

    assert_eq!(
        find_term_positions(&tokens, "app", false),
        vec![1],
        "exact mode should only match 'app'"
    );
    assert_eq!(
        find_term_positions(&tokens, "app", true),
        vec![0, 1, 2],
        "prefix mode should match 'apple', 'app', and 'application'"
    );
}

/// TODO: Document compute_prefix_eligible_modes.
#[test]
fn compute_prefix_eligible_modes() {
    assert_eq!(
        compute_prefix_eligible("prefixAll", 3, "red fox "),
        vec![true, true, true]
    );
    assert_eq!(
        compute_prefix_eligible("prefixNone", 3, "red fox"),
        vec![false, false, false]
    );
    assert_eq!(
        compute_prefix_eligible("prefixLast", 3, "red fox j"),
        vec![false, false, true],
        "prefixLast enables only the final term"
    );
    assert_eq!(
        compute_prefix_eligible("prefixLast", 3, "red fox j "),
        vec![false, false, false],
        "trailing space disables prefix on last term"
    );
}

// --- A4: exactOnSingleWordQuery unit tests ---

/// TODO: Document exact_vs_prefix_attribute_mode_single_token_attribute_is_exact.
#[test]
fn exact_vs_prefix_attribute_mode_single_token_attribute_is_exact() {
    // "attribute" mode: single-word query "red" against doc with title:"Red" (1 token → exact attribute match)
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![(0usize, vec!["red".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &[],
    );
    assert_eq!(
        result, 0,
        "single-token attribute match should be exact (0) in 'attribute' mode"
    );
}

/// TODO: Document exact_vs_prefix_attribute_mode_multi_token_attribute_is_prefix.
#[test]
fn exact_vs_prefix_attribute_mode_multi_token_attribute_is_prefix() {
    // "attribute" mode: single-word query "red" against doc with title:"Red Shoes" (2 tokens → not full attribute)
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![(0usize, vec!["red".to_string(), "shoes".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &[],
    );
    assert_eq!(
        result, 1,
        "multi-token attribute should not count as exact in 'attribute' mode → prefix tier (1)"
    );
}

/// TODO: Document exact_vs_prefix_word_mode_any_token_match_is_exact.
#[test]
fn exact_vs_prefix_word_mode_any_token_match_is_exact() {
    // "word" mode: single-word query "red" — any token match is exact, including in multi-token attributes
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![(0usize, vec!["red".to_string(), "shoes".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "word",
        &[],
    );
    assert_eq!(
        result, 0,
        "'word' mode: any matching token counts as exact → 0"
    );
}

/// TODO: Document exact_vs_prefix_none_mode_always_exact_for_single_word.
#[test]
fn exact_vs_prefix_none_mode_always_exact_for_single_word() {
    // "none" mode: exact tier disabled for single-word queries → always return 0
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![(0usize, vec!["red".to_string(), "shoes".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "none",
        &[],
    );
    assert_eq!(
        result, 0,
        "'none' mode disables exact distinction for single-word queries → always 0"
    );
}

/// TODO: Document exact_vs_prefix_multi_word_query_unaffected_by_exact_on_single_word_setting.
#[test]
fn exact_vs_prefix_multi_word_query_unaffected_by_exact_on_single_word_setting() {
    // Multi-word query: "attribute" setting has no effect — uses word semantics
    // query "red shoes", doc has both tokens → exact for "shoes" (prefix-eligible last term)
    let query_terms = vec!["red".to_string(), "shoes".to_string()];
    let tokens_by_path = vec![(0usize, vec!["red".to_string(), "shoes".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![false, true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &[],
    );
    assert_eq!(
        result, 0,
        "multi-word query uses word semantics regardless of exactOnSingleWordQuery"
    );
}

// --- A3: disableExactOnAttributes unit tests ---

/// TODO: Document exact_vs_prefix_disable_exact_on_attributes_excludes_disabled_from_exact_check.
#[test]
fn exact_vs_prefix_disable_exact_on_attributes_excludes_disabled_from_exact_check() {
    // Exact match only in disabled attribute (title), description only has prefix match → prefix tier
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![
        (0usize, vec!["red".to_string()]), // title (disabled) — 1 token, exact attribute match if not disabled
        (1usize, vec!["red".to_string(), "shoes".to_string()]), // description (enabled) — 2 tokens, not exact in attribute mode
    ];
    let searchable_paths = vec!["title".to_string(), "description".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &["title".to_string()],
    );
    assert_eq!(
        result, 1,
        "title disabled: only description counts; description has prefix-only → tier 1"
    );
}

/// TODO: Document exact_vs_prefix_without_disable_title_gives_exact.
#[test]
fn exact_vs_prefix_without_disable_title_gives_exact() {
    // Same doc, same settings, but title NOT disabled → exact via single-token title
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![
        (0usize, vec!["red".to_string()]),
        (1usize, vec!["red".to_string(), "shoes".to_string()]),
    ];
    let searchable_paths = vec!["title".to_string(), "description".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &[],
    );
    assert_eq!(
        result, 0,
        "title enabled: single-token exact match in title → exact tier (0)"
    );
}

/// TODO: Document exact_vs_prefix_disabled_attr_only_match_returns_non_exact.
#[test]
fn exact_vs_prefix_disabled_attr_only_match_returns_non_exact() {
    // Doc matches "red" ONLY on disabled attribute (description), title has no match
    let query_terms = vec!["red".to_string()];
    let tokens_by_path = vec![
        (0usize, vec!["blue".to_string()]), // title (enabled) — no match
        (1usize, vec!["red".to_string()]),  // description (disabled) — match
    ];
    let searchable_paths = vec!["title".to_string(), "description".to_string()];
    let prefix_eligible = vec![true];
    let result = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &[],
        "attribute",
        &["description".to_string()],
    );
    assert_eq!(
        result, 1,
        "match only on disabled attribute should NOT get exact tier credit"
    );
}

/// TODO: Document alternatives_as_exact_ignore_plurals_counts_plural_as_exact.
#[test]
fn alternatives_as_exact_ignore_plurals_counts_plural_as_exact() {
    let query_terms = vec!["shoe".to_string()];
    let tokens_by_path = vec![(0usize, vec!["shoes".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let plural_map = HashMap::from([(
        "shoe".to_string(),
        vec!["shoe".to_string(), "shoes".to_string()],
    )]);

    let no_alternatives = build_term_alternatives(&query_terms, &[], None, Some(&plural_map));
    let with_ignore_plurals = build_term_alternatives(
        &query_terms,
        &["ignorePlurals".to_string()],
        None,
        Some(&plural_map),
    );

    let no_alternatives_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &no_alternatives,
        "word",
        &[],
    );
    let with_ignore_plurals_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &with_ignore_plurals,
        "word",
        &[],
    );

    assert_eq!(
        no_alternatives_bucket, 1,
        "without alternativesAsExact, plural-only hit should stay non-exact"
    );
    assert_eq!(
        with_ignore_plurals_bucket, 0,
        "ignorePlurals should promote plural form to exact"
    );
}

/// TODO: Document alternatives_as_exact_single_word_synonym_counts_synonym_as_exact.
#[test]
fn alternatives_as_exact_single_word_synonym_counts_synonym_as_exact() {
    let query_terms = vec!["trousers".to_string()];
    let tokens_by_path = vec![(0usize, vec!["pants".to_string(), "trousersly".to_string()])];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let mut synonym_store = SynonymStore::new();
    synonym_store.insert(Synonym::Regular {
        object_id: "syn-1".to_string(),
        synonyms: vec!["pants".to_string(), "trousers".to_string()],
    });

    let no_alternatives = build_term_alternatives(&query_terms, &[], Some(&synonym_store), None);
    let with_single_word_synonym = build_term_alternatives(
        &query_terms,
        &["singleWordSynonym".to_string()],
        Some(&synonym_store),
        None,
    );

    let no_alternatives_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &no_alternatives,
        "word",
        &[],
    );
    let with_single_word_synonym_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &with_single_word_synonym,
        "word",
        &[],
    );

    assert_eq!(
        no_alternatives_bucket, 1,
        "without alternativesAsExact, only prefix-quality signal should be non-exact"
    );
    assert_eq!(
        with_single_word_synonym_bucket, 0,
        "singleWordSynonym should promote synonym token hit to exact"
    );
}

/// TODO: Document alternatives_as_exact_multi_word_synonym_counts_contiguous_sequence_as_exact.
#[test]
fn alternatives_as_exact_multi_word_synonym_counts_contiguous_sequence_as_exact() {
    let query_terms = vec!["ny".to_string()];
    let tokens_by_path = vec![(
        0usize,
        vec!["new".to_string(), "york".to_string(), "nyc".to_string()],
    )];
    let searchable_paths = vec!["title".to_string()];
    let prefix_eligible = vec![true];
    let mut synonym_store = SynonymStore::new();
    synonym_store.insert(Synonym::OneWay {
        object_id: "syn-2".to_string(),
        input: "ny".to_string(),
        synonyms: vec!["new york".to_string()],
    });

    let no_alternatives = build_term_alternatives(&query_terms, &[], Some(&synonym_store), None);
    let with_multi_word_synonym = build_term_alternatives(
        &query_terms,
        &["multiWordsSynonym".to_string()],
        Some(&synonym_store),
        None,
    );

    let no_alternatives_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &no_alternatives,
        "word",
        &[],
    );
    let with_multi_word_synonym_bucket = compute_exact_vs_prefix_bucket(
        &query_terms,
        &tokens_by_path,
        &searchable_paths,
        &prefix_eligible,
        &with_multi_word_synonym,
        "word",
        &[],
    );

    assert_eq!(
        no_alternatives_bucket, 1,
        "without alternativesAsExact, this should remain a non-exact prefix scenario"
    );
    assert_eq!(
        with_multi_word_synonym_bucket, 0,
        "multiWordsSynonym should treat contiguous 'new york' sequence as exact"
    );
}

/// TODO: Document ranking_attribute_before_exact_per_algolia_default.
#[test]
fn ranking_attribute_before_exact_per_algolia_default() {
    let mut all_results = vec![
        ScoredDocument {
            // Prefix-only match in higher-priority attribute (title, index 0)
            document: Document {
                id: "doc_attribute".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("reddish".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("blue".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            // Exact match in lower-priority attribute (description, index 1)
            document: Document {
                id: "doc_exact".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("blue".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("red".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
    ];

    // Attribute precedence is enabled only with an explicit ordered list.
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        ..Default::default()
    };

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "red",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixLast",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results[0].document.id, "doc_attribute",
        "attribute criterion must outrank exact criterion (Algolia default order)"
    );
}

/// TODO: Document ranking_setting_can_put_exact_before_attribute.
#[test]
fn ranking_setting_can_put_exact_before_attribute() {
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "doc_attribute".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("reddish".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("blue".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc_exact".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("blue".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("red".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
    ];
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        ranking: Some(vec![
            "typo".to_string(),
            "geo".to_string(),
            "words".to_string(),
            "filters".to_string(),
            "proximity".to_string(),
            "exact".to_string(),
            "attribute".to_string(),
            "custom".to_string(),
        ]),
        ..Default::default()
    };

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "red",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixLast",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results[0].document.id, "doc_exact",
        "ranking setting should allow exact to outrank attribute when reordered"
    );
}

/// TODO: Document attribute_criteria_computed_by_min_proximity_changes_attribute_winner.
#[test]
fn attribute_criteria_computed_by_min_proximity_changes_attribute_winner() {
    // Keep proximity/effectively all earlier tiers tied via minProximity clamp and equal doc lengths.
    // Doc A defaults to attribute 0 (title) due first-match behavior, but has the full term pair
    // only in attribute 1 with a worse distance. Doc B matches only in attribute 1.
    let base_results = vec![
        ScoredDocument {
            document: Document {
                id: "z_doc_a".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("red".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("red x x x shoes".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "a_doc_b".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("blue".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("red shoes x x x".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
    ];

    let ordered_settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        ..Default::default()
    };
    let mut default_ranked = base_results.clone();
    sort_results_with_stage2_ranking(
        &mut default_ranked,
        Stage2RankingContext {
            query_text: "red shoes",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: Some(&ordered_settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: Some(10),
        },
    );
    assert_eq!(
        default_ranked[0].document.id, "z_doc_a",
        "default behavior uses first matching attribute index (attribute 0 beats attribute 1)"
    );

    let mut min_proximity_ranked = base_results;
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        attribute_criteria_computed_by_min_proximity: Some(true),
        ..Default::default()
    };
    sort_results_with_stage2_ranking(
        &mut min_proximity_ranked,
        Stage2RankingContext {
            query_text: "red shoes",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: Some(10),
        },
    );
    assert_eq!(
        min_proximity_ranked[0].document.id, "a_doc_b",
        "min-proximity attribute mode should demote doc A's attribute-0 single-term match"
    );
}

/// TODO: Document attribute_criteria_computed_by_min_proximity_single_term_no_effect.
#[test]
fn attribute_criteria_computed_by_min_proximity_single_term_no_effect() {
    let base_results = vec![
        ScoredDocument {
            document: Document {
                id: "doc_a".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("red".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("blue".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc_b".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("blue".to_string())),
                    (
                        "description".to_string(),
                        FieldValue::Text("red".to_string()),
                    ),
                ]),
            },
            score: 10.0,
        },
    ];

    let mut default_ranked = base_results.clone();
    sort_results_with_stage2_ranking(
        &mut default_ranked,
        Stage2RankingContext {
            query_text: "red",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: None,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    let settings = IndexSettings {
        attribute_criteria_computed_by_min_proximity: Some(true),
        ..Default::default()
    };
    let mut min_proximity_ranked = base_results;
    sort_results_with_stage2_ranking(
        &mut min_proximity_ranked,
        Stage2RankingContext {
            query_text: "red",
            searchable_paths: &["title".to_string(), "description".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        default_ranked
            .iter()
            .map(|doc| doc.document.id.as_str())
            .collect::<Vec<_>>(),
        min_proximity_ranked
            .iter()
            .map(|doc| doc.document.id.as_str())
            .collect::<Vec<_>>(),
        "single-term queries should not change attribute ordering under min-proximity mode"
    );
}

/// TODO: Document sort_results_with_stage2_ranking_filters_below_relevancy_strictness_threshold.
#[test]
fn sort_results_with_stage2_ranking_filters_below_relevancy_strictness_threshold() {
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "high_relevance".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("foo".to_string())),
                    ("priority".to_string(), FieldValue::Integer(100)),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "mid_relevance".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("foo".to_string())),
                    ("priority".to_string(), FieldValue::Integer(50)),
                ]),
            },
            score: 7.0,
        },
        ScoredDocument {
            document: Document {
                id: "low_relevance".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("foo".to_string())),
                    ("priority".to_string(), FieldValue::Integer(10)),
                ]),
            },
            score: 1.0,
        },
    ];

    let settings = IndexSettings {
        custom_ranking: Some(vec!["desc(priority)".to_string()]),
        ..Default::default()
    };

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "foo",
            searchable_paths: &["title".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "attribute",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: Some(50),
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results.len(),
        2,
        "relevancyStrictness=50 should filter out low-scoring docs"
    );
    assert_eq!(
        all_results[0].document.id, "high_relevance",
        "highest scoring/priority doc should remain first"
    );
    assert_eq!(
        all_results[1].document.id, "mid_relevance",
        "remaining docs should stay sorted by custom ranking"
    );
}

#[test]
fn configured_custom_ranking_precedes_bm25_after_builtin_ties() {
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "pbv2-trail-001".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("trail".to_string())),
                    ("popularity".to_string(), FieldValue::Integer(100)),
                    ("price".to_string(), FieldValue::Integer(20)),
                ]),
            },
            score: 1.0,
        },
        ScoredDocument {
            document: Document {
                id: "pbv2-trail-002".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("trail".to_string())),
                    ("popularity".to_string(), FieldValue::Integer(100)),
                    ("price".to_string(), FieldValue::Integer(30)),
                ]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "pbv2-trail-003".to_string(),
                fields: HashMap::from([
                    ("title".to_string(), FieldValue::Text("trail".to_string())),
                    ("popularity".to_string(), FieldValue::Integer(90)),
                    ("price".to_string(), FieldValue::Integer(10)),
                ]),
            },
            score: 20.0,
        },
    ];
    let settings = IndexSettings {
        ranking: Some(
            [
                "typo",
                "geo",
                "words",
                "filters",
                "proximity",
                "attribute",
                "exact",
                "custom",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        custom_ranking: Some(vec![
            "desc(popularity)".to_string(),
            "asc(price)".to_string(),
        ]),
        ..Default::default()
    };

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "trail",
            searchable_paths: &["title".to_string()],
            settings: Some(&settings),
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results
            .iter()
            .map(|result| result.document.id.as_str())
            .collect::<Vec<_>>(),
        ["pbv2-trail-001", "pbv2-trail-002", "pbv2-trail-003"],
        "customRanking must decide built-in ties before tuned BM25 and document ID"
    );
}

/// TODO: Document proximity_two_word_query_closer_doc_ranks_first.
#[test]
fn proximity_two_word_query_closer_doc_ranks_first() {
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "far".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("red big leather shoes".to_string()),
                )]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "close".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("red shoes".to_string()),
                )]),
            },
            score: 10.0,
        },
    ];

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "red shoes",
            searchable_paths: &["title".to_string()],
            settings: None,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results[0].document.id, "close",
        "closer proximity (adjacent terms) must rank before farther proximity"
    );
}

/// TODO: Document proximity_single_term_query_both_docs_equal_bucket.
#[test]
fn proximity_single_term_query_both_docs_equal_bucket() {
    // Both docs have the same structure/length so BM25 scores are equal
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "doc_b".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("shoes blue".to_string()),
                )]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc_a".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("shoes pink".to_string()),
                )]),
            },
            score: 10.0,
        },
    ];

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "shoes",
            searchable_paths: &["title".to_string()],
            settings: None,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    // Single-term: proximity bucket = 0 for both. Falls through to doc_id tiebreaker.
    assert_eq!(
        all_results[0].document.id, "doc_a",
        "single-term query: proximity is 0 for both, should fall through to tiebreaker"
    );
}

/// TODO: Document proximity_three_term_query_sum_of_adjacent_pairs.
#[test]
fn proximity_three_term_query_sum_of_adjacent_pairs() {
    // Query "a b c"
    // Doc1: "a b x x x x c" → dist(a,b)=1, dist(b,c)=5 → sum=6
    // Doc2: "a x x b x c"   → dist(a,b)=3, dist(b,c)=2 → sum=5
    // Doc2 should rank first (lower sum)
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "doc1".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("a b x x x x c".to_string()),
                )]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc2".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("a x x b x c".to_string()),
                )]),
            },
            score: 10.0,
        },
    ];

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "a b c",
            searchable_paths: &["title".to_string()],
            settings: None,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        },
    );

    assert_eq!(
        all_results[0].document.id, "doc2",
        "three-term query: sum of adjacent-pair distances should determine ordering (5 < 6)"
    );
}

/// TODO: Document proximity_min_proximity_clamps_pair_distances.
#[test]
fn proximity_min_proximity_clamps_pair_distances() {
    // With minProximity=3:
    // All docs have 5 tokens to equalize BM25 scores.
    // Doc1: "red shoes x x x"     → raw dist=1, clamped to 3 → sum=3
    // Doc2: "red x shoes x x"     → raw dist=2, clamped to 3 → sum=3 (tied with doc1)
    // Doc3: "red x x x shoes"     → raw dist=4, stays 4      → sum=4 (ranks last)
    let mut all_results = vec![
        ScoredDocument {
            document: Document {
                id: "doc3_far".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("red x x x shoes".to_string()),
                )]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc1_close".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("red shoes x x x".to_string()),
                )]),
            },
            score: 10.0,
        },
        ScoredDocument {
            document: Document {
                id: "doc2_medium".to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    FieldValue::Text("red x shoes x x".to_string()),
                )]),
            },
            score: 10.0,
        },
    ];

    sort_results_with_stage2_ranking(
        &mut all_results,
        Stage2RankingContext {
            query_text: "red shoes",
            searchable_paths: &["title".to_string()],
            settings: None,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixNone",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: "",
            camel_case_attributes: &[],
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: Some(3),
        },
    );

    // doc1 and doc2 should be tied (both clamped to 3) — tiebroken by doc_id
    assert_eq!(
        all_results[0].document.id, "doc1_close",
        "minProximity=3: docs with raw dist 1 and 2 both clamp to 3, tiebroken by id"
    );
    assert_eq!(
        all_results[1].document.id, "doc2_medium",
        "minProximity=3: doc2 also clamped to 3, tied with doc1"
    );
    assert_eq!(
        all_results[2].document.id, "doc3_far",
        "minProximity=3: doc3 has raw dist 4 > 3, ranks last"
    );
}

/// TODO: Document tenant_doc_count_returns_correct_count.
#[tokio::test]
async fn tenant_doc_count_returns_correct_count() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("t1").unwrap();

    let docs = vec![
        Document {
            id: "d1".to_string(),
            fields: HashMap::from([(
                "name".to_string(),
                crate::types::FieldValue::Text("Alice".to_string()),
            )]),
        },
        Document {
            id: "d2".to_string(),
            fields: HashMap::from([(
                "name".to_string(),
                crate::types::FieldValue::Text("Bob".to_string()),
            )]),
        },
        Document {
            id: "d3".to_string(),
            fields: HashMap::from([(
                "name".to_string(),
                crate::types::FieldValue::Text("Carol".to_string()),
            )]),
        },
    ];
    manager.add_documents_sync("t1", docs).await.unwrap();

    let count = manager.tenant_doc_count("t1");
    assert_eq!(count, Some(3), "should have 3 docs after adding 3");
}

#[tokio::test]
async fn tenant_durable_doc_count_reads_committed_unloaded_index_without_loading() {
    let tmp = TempDir::new().unwrap();
    let creator = IndexManager::new(tmp.path());
    creator.create_tenant("durable_count").unwrap();
    creator
        .add_documents_sync(
            "durable_count",
            vec![
                write_queue_test_document("d1", "one"),
                write_queue_test_document("d2", "two"),
            ],
        )
        .await
        .unwrap();

    let reader = IndexManager::new(tmp.path());
    assert_eq!(reader.loaded_count(), 0);
    assert_eq!(reader.tenant_durable_doc_count("durable_count").unwrap(), 2);
    assert_eq!(
        reader.loaded_count(),
        0,
        "durable counting must not recover, replay, create a writer, or insert into loaded"
    );
}

#[tokio::test]
async fn searcher_count_matches_insert_upsert_delete_compact_restart() {
    let tmp = TempDir::new().unwrap();
    let tenant_id = "searcher_count_lifecycle";
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(tenant_id).unwrap();

    manager
        .add_documents_insert_sync(
            tenant_id,
            vec![
                write_queue_test_document("d1", "one"),
                write_queue_test_document("d2", "two"),
            ],
        )
        .await
        .unwrap();
    assert_searcher_count(&manager, tenant_id, 2);

    manager
        .add_documents_sync(
            tenant_id,
            vec![write_queue_test_document("d2", "two updated")],
        )
        .await
        .unwrap();
    assert_searcher_count(&manager, tenant_id, 2);

    manager
        .delete_documents_sync(tenant_id, vec!["d1".to_string()])
        .await
        .unwrap();
    assert_searcher_count(&manager, tenant_id, 1);

    manager.compact_index_sync(tenant_id).await.unwrap();
    assert_searcher_count(&manager, tenant_id, 1);

    manager.unload(&tenant_id.to_string()).unwrap();
    assert_eq!(manager.tenant_doc_count(tenant_id), None);
    manager.get_or_load(tenant_id).unwrap();
    assert_searcher_count(&manager, tenant_id, 1);
}

#[tokio::test]
async fn tenant_doc_count_returns_none_for_unloaded() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    assert_eq!(manager.tenant_doc_count("nonexistent"), None);
}

#[tokio::test]
async fn loaded_tenant_ids_returns_correct_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("alpha").unwrap();
    manager.create_tenant("beta").unwrap();

    let mut ids = manager.loaded_tenant_ids();
    ids.sort();
    assert_eq!(ids, vec!["alpha", "beta"]);
}

#[tokio::test]
async fn loaded_tenant_ids_empty_when_no_tenants() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    assert!(manager.loaded_tenant_ids().is_empty());
}

/// TODO: Document all_tenant_oplog_seqs_returns_seqs_after_writes.
#[tokio::test]
async fn all_tenant_oplog_seqs_returns_seqs_after_writes() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("t1").unwrap();

    let docs = vec![Document {
        id: "d1".to_string(),
        fields: HashMap::from([(
            "name".to_string(),
            crate::types::FieldValue::Text("Alice".to_string()),
        )]),
    }];
    manager.add_documents_sync("t1", docs).await.unwrap();

    let seqs = manager.all_tenant_oplog_seqs();
    assert!(!seqs.is_empty(), "should have at least one entry");
    let (tid, seq) = &seqs[0];
    assert_eq!(tid, "t1");
    assert!(*seq > 0, "seq should be > 0 after a write");
}

#[cfg(feature = "vector-search")]
#[path = "vector_tests.rs"]
mod vector_tests;

#[cfg(feature = "vector-search")]
#[path = "vector_tail_recovery_tests.rs"]
mod vector_tail_recovery_tests;

#[path = "link_staging_tests.rs"]
mod link_staging_tests;

#[path = "writer_budget_tests.rs"]
mod writer_budget_tests;

#[path = "clear_admission_tests.rs"]
mod clear_admission_tests;

#[cfg(feature = "vector-search")]
#[path = "clear_vector_crash_tests.rs"]
mod clear_vector_crash_tests;

#[path = "writer_slot_timeout_tests.rs"]
mod writer_slot_timeout_tests;

// ── validate_index_name ──

#[test]
fn index_name_valid() {
    assert!(validate_index_name("my-index_123").is_ok());
    assert!(validate_index_name("products").is_ok());
    assert!(validate_index_name("test.v2").is_ok());
}

#[test]
fn index_name_rejects_reserved_storage_names() {
    for reserved in [".publication", ".publication_quarantine"] {
        let err = validate_index_name(reserved).unwrap_err().to_string();
        assert!(
            err.contains("reserved publication namespace"),
            "{reserved} should explain reserved namespace rejection, got: {err}"
        );
    }

    assert!(validate_index_name(".publication_archive").is_err());
    assert!(validate_index_name("_shadow").is_err());
    assert!(validate_index_name("analytics").is_err());
    assert!(validate_index_name("publication").is_ok());
    assert!(validate_index_name("test.v2").is_ok());
}

#[test]
fn index_name_rejects_path_traversal() {
    assert!(validate_index_name("../etc/passwd").is_err());
    assert!(validate_index_name("..").is_err());
    assert!(validate_index_name("foo/../../bar").is_err());
    assert!(validate_index_name("foo\\bar").is_err());
}

#[test]
fn index_name_rejects_empty() {
    assert!(validate_index_name("").is_err());
}

#[test]
fn index_name_rejects_null_bytes() {
    assert!(validate_index_name("test\0name").is_err());
}

#[test]
fn index_name_rejects_too_long() {
    let long_name = "a".repeat(MAX_INDEX_NAME_BYTES + 1);
    assert!(validate_index_name(&long_name).is_err());
}

#[tokio::test]
async fn create_tenant_rejects_path_traversal() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let result = manager.create_tenant("../escape");
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("path traversal"), "got: {msg}");
}

/// TODO: Document create_tenant_rejects_reserved_publication_roots_before_directory_creation.
#[tokio::test]
async fn create_tenant_rejects_reserved_publication_roots_before_directory_creation() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());

    for reserved in [".publication", ".publication_quarantine"] {
        let err = manager.create_tenant(reserved).unwrap_err().to_string();
        assert!(
            err.contains("reserved publication namespace"),
            "{reserved} should explain reserved namespace rejection, got: {err}"
        );
        assert!(
            !tmp.path().join(reserved).exists(),
            "{reserved} must not be created as a tenant directory"
        );
    }

    manager.create_tenant("test.v2").unwrap();
    assert!(tmp.path().join("test.v2").is_dir());
}

/// TODO: Document get_or_load_rejects_reserved_publication_roots_before_loading.
#[tokio::test]
async fn get_or_load_rejects_reserved_publication_roots_before_loading() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());

    for reserved in [".publication", ".publication_quarantine"] {
        std::fs::create_dir_all(tmp.path().join(reserved)).unwrap();
        let err = match manager.get_or_load(reserved) {
            Ok(_) => panic!("{reserved} must not load as a tenant"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("reserved publication namespace"),
            "{reserved} should explain reserved namespace rejection, got: {err}"
        );
        assert!(
            !manager
                .loaded_tenant_ids()
                .iter()
                .any(|tenant| tenant == reserved),
            "{reserved} must not populate loaded_tenant_ids"
        );
    }
}

/// TODO: Document read_side_getters_reject_path_traversal_tenant_ids.
#[tokio::test]
async fn read_side_getters_reject_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());

    // Create files in a sibling path that would be reachable via "../..."
    // if tenant IDs were not validated at read boundaries.
    let (escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_getters_reject_path_traversal");
    std::fs::create_dir_all(escape_dir.path()).unwrap();
    IndexSettings::default()
        .save(escape_dir.path().join("settings.json"))
        .unwrap();
    RuleStore::new()
        .save(&escape_dir.path().join("rules.json"))
        .unwrap();
    SynonymStore::new()
        .save(escape_dir.path().join("synonyms.json"))
        .unwrap();

    assert!(manager.get_settings(&bad_id).is_none());
    assert!(manager.get_rules(&bad_id).is_none());
    assert!(manager.get_synonyms(&bad_id).is_none());
}

#[tokio::test]
async fn delete_tenant_rejects_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let (escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_delete_reject_path_traversal");
    std::fs::create_dir_all(escape_dir.path()).unwrap();

    let result = manager.delete_tenant(&bad_id).await;
    assert!(result.is_err(), "delete_tenant should reject traversal IDs");
    assert!(
        escape_dir.path().exists(),
        "path traversal must not delete sibling paths"
    );
}

/// TODO: Document import_tenant_rejects_path_traversal_tenant_ids.
#[tokio::test]
async fn import_tenant_rejects_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let src_path = tmp.path().join("import_src");
    std::fs::create_dir_all(&src_path).unwrap();
    std::fs::write(src_path.join("settings.json"), "{}").unwrap();

    let (escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_import_reject_path_traversal");
    let result = manager.import_tenant(&bad_id, &src_path).await;
    assert!(result.is_err(), "import_tenant should reject traversal IDs");
    assert!(
        !escape_dir.path().exists(),
        "path traversal must not create sibling destination paths"
    );
}

#[tokio::test]
async fn export_tenant_rejects_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let (_escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_export_reject_path_traversal");
    let result = manager.export_tenant(&bad_id, tmp.path().join("export_target"));
    assert!(result.is_err(), "export_tenant should reject traversal IDs");
}

#[tokio::test]
async fn export_tenant_rejects_parent_traversal_destinations_without_task_leaks() {
    let tmp = TempDir::new().unwrap();
    let tenant_id = "tenant_a".to_string();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(&tenant_id).unwrap();
    let (escape_dir, escaped_destination) =
        TraversalEscapeDirGuard::new(&tmp, "escape_export_reject_destination_traversal");
    let before_tasks = task_key_snapshot(&manager);

    let result = manager.export_tenant(&tenant_id, PathBuf::from(&escaped_destination));
    let after_tasks = task_key_snapshot(&manager);
    let leaked_task_keys: Vec<_> = after_tasks
        .keys()
        .filter(|key| !before_tasks.contains_key(*key))
        .cloned()
        .collect();

    assert!(
        matches!(result, Err(FlapjackError::InvalidQuery(_))),
        "export_tenant should reject parent traversal in destination paths, got {result:?}"
    );
    assert_eq!(
        leaked_task_keys,
        Vec::<String>::new(),
        "destination-path rejection must not register export tasks; leaked {leaked_task_keys:?}"
    );
    assert!(
        !escape_dir.path().exists(),
        "destination-path traversal must not create sibling export directories"
    );
}

#[tokio::test]
async fn closed_export_channel_rejects_without_registering_task_aliases() {
    let tmp = TempDir::new().unwrap();
    let tenant_id = "tenant_a".to_string();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(&tenant_id).unwrap();
    let mut manager = match Arc::try_unwrap(manager) {
        Ok(manager) => manager,
        Err(_) => panic!("test precondition: manager must have exactly one strong reference"),
    };
    manager.task_queue = crate::index::task_queue::TaskQueue::closed_for_test(
        manager.tasks.clone(),
        Arc::clone(&manager.task_retention),
    );
    let manager = Arc::new(manager);

    let before_tasks = task_key_snapshot(&manager);
    let result = manager.export_tenant(&tenant_id, tmp.path().join("closed_export"));
    let after_tasks = task_key_snapshot(&manager);
    let new_tasks: BTreeMap<_, _> = after_tasks
        .iter()
        .filter(|(key, _)| !before_tasks.contains_key(*key))
        .map(|(key, task)| (key.clone(), task.clone()))
        .collect();
    let export_prefix = format!("export_{tenant_id}_");
    let canonical_export_keys: Vec<_> = new_tasks
        .keys()
        .filter(|key| key.starts_with(&export_prefix))
        .cloned()
        .collect();
    let numeric_export_aliases: Vec<_> = new_tasks
        .iter()
        .filter(|(key, task)| {
            task.id.starts_with(&export_prefix) && **key == task.numeric_id.to_string()
        })
        .map(|(key, task)| (key.clone(), task.id.clone()))
        .collect();
    let pending_tasks: Vec<_> = new_tasks
        .iter()
        .filter(|(_, task)| matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing))
        .map(|(key, task)| (key.clone(), task.id.clone(), task.status.clone()))
        .collect();

    assert!(
        matches!(result, Err(FlapjackError::QueueFull)),
        "closed export queue must reject admission with QueueFull, got {result:?}"
    );
    assert!(
        canonical_export_keys.is_empty(),
        "closed export queue must not publish canonical export task keys; leaked {canonical_export_keys:?}"
    );
    assert!(
        numeric_export_aliases.is_empty(),
        "closed export queue must not publish numeric export aliases; leaked {numeric_export_aliases:?}"
    );
    assert!(
        pending_tasks.is_empty(),
        "closed export queue must not add new Enqueued or Processing tasks; leaked {pending_tasks:?}"
    );
}

#[tokio::test]
async fn export_enqueue_success_registers_and_delivers_exact_command() {
    let tmp = TempDir::new().unwrap();
    let tenant_id = "tenant_a".to_string();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(&tenant_id).unwrap();

    let marker_name = "export_marker.txt";
    let marker_contents = "known export marker contents\n";
    std::fs::write(
        manager.base_path.join(&tenant_id).join(marker_name),
        marker_contents,
    )
    .unwrap();

    let export_root = tmp.path().join("exports");
    let export_dest = export_root.join("export_success");
    let sibling_dest = export_root.join("export_sibling");
    let task_id = manager
        .export_tenant(&tenant_id, export_dest.clone())
        .unwrap();

    assert!(
        task_id.starts_with("export_tenant_a_"),
        "canonical export task id should be tenant-scoped, got {task_id}"
    );
    let canonical = manager.get_task(&task_id).unwrap();
    let numeric_alias = manager.get_task(&canonical.numeric_id.to_string()).unwrap();
    assert_eq!(numeric_alias.id, canonical.id);
    assert_eq!(numeric_alias.numeric_id, canonical.numeric_id);
    assert_eq!(
        numeric_alias.received_documents,
        canonical.received_documents
    );
    assert_eq!(canonical.received_documents, 0);

    let terminal = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let task = manager.get_task(&task_id).unwrap();
            if !matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing) {
                break task;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("canonical export task must reach a terminal status");
    assert_eq!(
        terminal.status,
        TaskStatus::Succeeded,
        "healthy export should succeed through the real worker"
    );
    assert_eq!(terminal.id, canonical.id);
    assert_eq!(terminal.numeric_id, canonical.numeric_id);
    assert_eq!(terminal.received_documents, canonical.received_documents);
    let terminal_numeric_alias = manager.get_task(&terminal.numeric_id.to_string()).unwrap();
    assert_eq!(terminal_numeric_alias.status, TaskStatus::Succeeded);
    assert_eq!(terminal_numeric_alias.id, terminal.id);
    assert_eq!(terminal_numeric_alias.numeric_id, terminal.numeric_id);
    assert_eq!(
        std::fs::read_to_string(export_dest.join(marker_name)).unwrap(),
        marker_contents
    );
    assert!(
        !sibling_dest.exists(),
        "healthy export must write only the requested destination"
    );
}

#[tokio::test]
async fn get_or_create_oplog_rejects_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let (escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_oplog_reject_path_traversal");
    assert!(
        manager.get_or_create_oplog(&bad_id).is_none(),
        "get_or_create_oplog should reject traversal IDs"
    );
    assert!(
        !escape_dir.path().exists(),
        "path traversal must not create sibling oplog directories"
    );
}

#[tokio::test]
async fn tenant_storage_bytes_rejects_path_traversal_tenant_ids() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());

    let (escape_dir, bad_id) =
        TraversalEscapeDirGuard::new(&tmp, "escape_storage_reject_path_traversal");
    std::fs::create_dir_all(escape_dir.path()).unwrap();
    std::fs::write(escape_dir.path().join("marker.txt"), "leak").unwrap();

    let leaked_bytes = manager.tenant_storage_bytes(&bad_id);
    assert_eq!(
        leaked_bytes, 0,
        "tenant_storage_bytes should not read outside base path"
    );
}

// ── Custom dictionary pipeline wiring tests ─────────────────────────

fn setup_manager_with_dictionaries(tmp: &TempDir) -> Arc<IndexManager> {
    let manager = IndexManager::new(tmp.path());
    let dm = Arc::new(crate::dictionaries::manager::DictionaryManager::new(
        tmp.path(),
    ));
    manager.set_dictionary_manager(dm);
    manager
}

/// TODO: Document test_custom_stopword_removes_term_from_query.
#[tokio::test]
async fn test_custom_stopword_removes_term_from_query() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();

    // Doc 1 matches only "delta", Doc 2 matches only "alpha"
    let docs = vec![
        Document {
            id: "d1".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("delta waves".to_string()),
            )]),
        },
        Document {
            id: "d2".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("alpha particles".to_string()),
            )]),
        },
    ];
    manager.add_documents_sync("t1", docs).await.unwrap();

    let en_langs = vec!["en".to_string()];
    let before = manager
        .search_with_options(
            "t1",
            "alpha delta",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                remove_stop_words: Some(&crate::query::stopwords::RemoveStopWordsValue::All),
                query_languages: Some(&en_langs),
                query_type: Some("prefixNone"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        before.total, 0,
        "without custom stopword wiring, 'alpha delta' requires both terms and returns no hits"
    );

    // Add "alpha" as a custom English stopword for application-a, searching index t1.
    // Also add conflicting "_default" stopword data so wrong-application lookup is observable.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Stopwords,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "sw-alpha",
                    "language": "en",
                    "word": "alpha",
                    "state": "enabled",
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID,
        crate::dictionaries::DictionaryName::Stopwords,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "sw-delta-default",
                    "language": "en",
                    "word": "delta",
                    "state": "enabled",
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    // Search "alpha delta" with removeStopWords=All.
    // "alpha" should be custom-stopped → query becomes "delta" → only d1 matches.
    // Without wiring: "alpha" is NOT a built-in stopword, so query stays "alpha delta"
    // and both docs match.
    let result = manager
        .search_with_options(
            "t1",
            "alpha delta",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                remove_stop_words: Some(&crate::query::stopwords::RemoveStopWordsValue::All),
                query_languages: Some(&en_langs),
                query_type: Some("prefixNone"),
                ..Default::default()
            },
        )
        .unwrap();

    // Only d1 should match — application-a stopword "alpha" should be used.
    // If "_default" leaks in, "delta" is removed instead and d2 matches.
    assert_eq!(
        result.total, 1,
        "custom stopword 'alpha' should remove it from query, leaving only 'delta'"
    );
    assert_eq!(result.documents[0].document.id, "d1");
}

/// Regression: stopwords stored under `_default` must NOT bleed into application-a searches.
#[tokio::test]
async fn test_stopword_isolation_no_cross_tenant_bleed() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();
    manager.create_tenant("t2").unwrap();

    let t1_docs = vec![
        Document {
            id: "d1".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("delta waves".to_string()),
            )]),
        },
        Document {
            id: "d2".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("alpha particles".to_string()),
            )]),
        },
    ];
    manager.add_documents_sync("t1", t1_docs).await.unwrap();
    let t2_docs = vec![
        Document {
            id: "tenant2-d1".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("delta comet".to_string()),
            )]),
        },
        Document {
            id: "tenant2-d2".to_string(),
            fields: HashMap::from([(
                "title".to_string(),
                crate::types::FieldValue::Text("alpha comet".to_string()),
            )]),
        },
    ];
    manager.add_documents_sync("t2", t2_docs).await.unwrap();

    // "application-a" should remove "alpha", while "application-b"/"_default" remove "delta".
    // A t1 search for "alpha delta" must therefore match d1 only.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Stopwords,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "sw-alpha",
                    "language": "en",
                    "word": "alpha",
                    "state": "enabled",
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        "application-b",
        crate::dictionaries::DictionaryName::Stopwords,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "sw-delta-tenant2",
                    "language": "en",
                    "word": "delta",
                    "state": "enabled",
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID,
        crate::dictionaries::DictionaryName::Stopwords,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "sw-delta-default",
                    "language": "en",
                    "word": "delta",
                    "state": "enabled",
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    let en_langs = vec!["en".to_string()];
    let result = manager
        .search_with_options(
            "t1",
            "alpha delta",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                remove_stop_words: Some(&crate::query::stopwords::RemoveStopWordsValue::All),
                query_languages: Some(&en_langs),
                query_type: Some("prefixNone"),
                ..Default::default()
            },
        )
        .unwrap();

    // Application-a must use its own stopword set ("alpha"), so query becomes "delta"
    // and returns d1. If "_default"/other-application data leaks in, "delta" is removed and d2 wins.
    assert_eq!(
        result.total, 1,
        "index t1 search must use application-a stopwords"
    );
    assert_eq!(result.documents[0].document.id, "d1");
}

/// TODO: Document test_custom_plural_expands_query.
#[tokio::test]
async fn test_custom_plural_expands_query() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();

    // Add document with "cacti" (custom plural of "cactus")
    let docs = vec![Document {
        id: "d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("beautiful cacti garden".to_string()),
        )]),
    }];
    manager.add_documents_sync("t1", docs).await.unwrap();

    let en_langs = vec!["en".to_string()];
    let before = manager
        .search_with_options(
            "t1",
            "cactus",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                ignore_plurals: Some(&crate::query::plurals::IgnorePluralsValue::All),
                query_languages: Some(&en_langs),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        before.total, 0,
        "without a custom plural entry, 'cactus' should not match 'cacti' here"
    );

    // Add custom plural pair [cactus, cacti] for application-a, searching index t1.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Plurals,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "pl-cactus",
                    "language": "en",
                    "words": ["cactus", "cacti"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    // Search for "cactus" with ignorePlurals=true — should expand to also match "cacti"
    let result = manager
        .search_with_options(
            "t1",
            "cactus",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                ignore_plurals: Some(&crate::query::plurals::IgnorePluralsValue::All),
                query_languages: Some(&en_langs),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(result.total, 1);
    assert_eq!(result.documents[0].document.id, "d1");
}

/// Regression: plurals stored under `_default` must NOT expand queries for application-a.
#[tokio::test]
async fn test_plural_isolation_no_cross_tenant_bleed() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();
    manager.create_tenant("t2").unwrap();

    let t1_docs = vec![Document {
        id: "d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("beautiful cacti garden".to_string()),
        )]),
    }];
    manager.add_documents_sync("t1", t1_docs).await.unwrap();
    let t2_docs = vec![Document {
        id: "tenant2-d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("beautiful cactuses greenhouse".to_string()),
        )]),
    }];
    manager.add_documents_sync("t2", t2_docs).await.unwrap();

    // "application-a" should expand cactus->cacti, while "application-b"/"_default" map cactus->cactuses.
    // A t1 search must therefore resolve to d1.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Plurals,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "pl-cactus",
                    "language": "en",
                    "words": ["cactus", "cacti"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        "application-b",
        crate::dictionaries::DictionaryName::Plurals,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "pl-cactus-tenant2",
                    "language": "en",
                    "words": ["cactus", "cactuses"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID,
        crate::dictionaries::DictionaryName::Plurals,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "pl-cactus-default",
                    "language": "en",
                    "words": ["cactus", "cactuses"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    let en_langs = vec!["en".to_string()];
    let result = manager
        .search_with_options(
            "t1",
            "cactus",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                ignore_plurals: Some(&crate::query::plurals::IgnorePluralsValue::All),
                query_languages: Some(&en_langs),
                ..Default::default()
            },
        )
        .unwrap();

    // Application-a configured [cactus, cacti], so cactus should match d1.
    // If "_default"/other-application data is used instead, expansion targets "cactuses" and d1 is missed.
    assert_eq!(
        result.total, 1,
        "index t1 search must use application-a plurals"
    );
    assert_eq!(result.documents[0].document.id, "d1");
}

/// TODO: Document test_custom_compound_decomposition_expands_query.
#[cfg(feature = "decompound")]
#[tokio::test]
async fn test_custom_compound_decomposition_expands_query() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();

    // Use a long first component (>12 chars) so split-alternative fallback cannot split it.
    // This makes the test validate the custom compound dictionary path specifically.
    let docs = vec![Document {
        id: "d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("ein xylophonographisch fest hier".to_string()),
        )]),
    }];
    manager.add_documents_sync("t1", docs).await.unwrap();

    let de_langs = vec!["de".to_string()];
    let before = manager
        .search_full_with_stop_words_with_hits_per_page_cap(
            "t1",
            "xylophonographischfest",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                query_languages: Some(&de_langs),
                decompound_query: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        before.total, 0,
        "without custom decomposition, this synthetic compound should not match"
    );

    // Add custom compound decomposition for application-a, searching index t1.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Compounds,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "cp-xylophonographischfest",
                    "language": "de",
                    "word": "xylophonographischfest",
                    "decomposition": ["xylophonographisch", "fest"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    // Search with decompound enabled — should expand via custom decomposition.
    let result = manager
        .search_full_with_stop_words_with_hits_per_page_cap(
            "t1",
            "xylophonographischfest",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                query_languages: Some(&de_langs),
                decompound_query: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(result.total, 1);
    assert_eq!(result.documents[0].document.id, "d1");
}

/// Regression: decompound entries under `_default` must NOT expand queries for application-a.
#[cfg(feature = "decompound")]
#[tokio::test]
async fn test_decompound_isolation_no_cross_tenant_bleed() {
    let tmp = TempDir::new().unwrap();
    let manager = setup_manager_with_dictionaries(&tmp);
    manager.create_tenant("t1").unwrap();
    manager.create_tenant("t2").unwrap();

    let t1_docs = vec![Document {
        id: "d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("ein xylophonographisch fest hier".to_string()),
        )]),
    }];
    manager.add_documents_sync("t1", t1_docs).await.unwrap();
    let t2_docs = vec![Document {
        id: "tenant2-d1".to_string(),
        fields: HashMap::from([(
            "title".to_string(),
            crate::types::FieldValue::Text("ein xylophon graphischfest dort".to_string()),
        )]),
    }];
    manager.add_documents_sync("t2", t2_docs).await.unwrap();

    // "application-a" should decompose to ["xylophonographisch","fest"], while "application-b"/"_default"
    // use conflicting decomposition terms that cannot match d1.
    // Disable built-in decompound for "_default" so this test isolates application routing.
    let dm = manager.dictionary_manager().unwrap();
    dm.batch(
        "application-a",
        crate::dictionaries::DictionaryName::Compounds,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "cp-xylophonographischfest",
                    "language": "de",
                    "word": "xylophonographischfest",
                    "decomposition": ["xylophonographisch", "fest"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    dm.batch(
        "application-b",
        crate::dictionaries::DictionaryName::Compounds,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "cp-xylophonographischfest-tenant2",
                    "language": "de",
                    "word": "xylophonographischfest",
                    "decomposition": ["nonsenseteil", "ohnetreffer"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();
    let mut default_settings = crate::dictionaries::DictionarySettings::default();
    default_settings.disable_standard_entries.insert(
        crate::dictionaries::DictionaryName::Compounds,
        [("de".to_string(), true)].into_iter().collect(),
    );
    dm.set_settings(
        crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID,
        &default_settings,
    )
    .unwrap();
    dm.batch(
        crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID,
        crate::dictionaries::DictionaryName::Compounds,
        &crate::dictionaries::BatchDictionaryRequest {
            clear_existing_dictionary_entries: false,
            requests: vec![crate::dictionaries::BatchRequest {
                action: crate::dictionaries::BatchAction::AddEntry,
                body: serde_json::json!({
                    "objectID": "cp-xylophonographischfest-default",
                    "language": "de",
                    "word": "xylophonographischfest",
                    "decomposition": ["nonsenseteil", "ohnetreffer"],
                    "type": "custom"
                }),
            }],
        },
    )
    .unwrap();

    let de_langs = vec!["de".to_string()];
    let result = manager
        .search_full_with_stop_words_with_hits_per_page_cap(
            "t1",
            "xylophonographischfest",
            &SearchOptions {
                dictionary_application_id: Some("application-a"),
                limit: 10,
                query_languages: Some(&de_langs),
                decompound_query: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    // Application-a configured the matching decomposition for d1.
    // If "_default"/other-application mappings are used, expansion misses d1.
    assert_eq!(
        result.total, 1,
        "index t1 search must use application-a compounds"
    );
    assert_eq!(result.documents[0].document.id, "d1");
}

/// A tenant quiesce must fence write admission for as long as the caller holds the
/// quiesce guard. Without the fence, a write (or a read that loads the tenant)
/// arriving after the write-queue sender is dropped spawns a replacement writer
/// behind the drain, so export/delete/import would operate on a tenant that has a
/// second live writer appending to it.
#[tokio::test]
async fn tenant_quiesce_fences_write_admission_until_the_guard_drops() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "quiesce_admission_handoff".to_string();

    manager.create_tenant(&tenant_id).unwrap();
    manager
        .add_documents_sync(
            &tenant_id,
            vec![write_queue_test_document("seed", "seed document")],
        )
        .await
        .unwrap();
    assert!(
        manager.write_task_handles.contains_key(&tenant_id),
        "seeded tenant must have a live persistent writer before quiesce"
    );

    let quiesce = manager.quiesce_tenant(&tenant_id).await.unwrap();

    assert!(
        !manager.write_task_handles.contains_key(&tenant_id),
        "quiesce must retire the drained write worker"
    );
    let admission_error = manager
        .add_documents(
            &tenant_id,
            vec![write_queue_test_document("racing", "racing write")],
        )
        .expect_err("write admission must be fenced while the tenant is quiesced");
    assert!(
        matches!(&admission_error, FlapjackError::IndexPaused(paused) if paused == &tenant_id),
        "quiesced admission must be a retriable IndexPaused, got {admission_error:?}"
    );
    manager
        .get_or_load(&tenant_id)
        .expect("reads must still load a quiesced tenant");
    assert!(
        !manager.write_queues.contains_key(&tenant_id),
        "no replacement write queue may be created while the tenant is quiesced"
    );
    assert!(
        !manager.write_task_handles.contains_key(&tenant_id),
        "no replacement write worker may race the quiesced tenant"
    );

    drop(quiesce);

    manager
        .add_documents_sync(
            &tenant_id,
            vec![write_queue_test_document("after", "after quiesce")],
        )
        .await
        .expect("dropping the quiesce guard must re-open write admission");
    assert!(
        manager.write_task_handles.contains_key(&tenant_id),
        "the first write after quiesce must create the replacement worker"
    );
    assert_eq!(
        manager
            .search(&tenant_id, "", None, None, 10)
            .unwrap()
            .total,
        2,
        "the replacement writer must append to the quiesced generation"
    );
}

/// A tenant load that already passed the pre-fence check must not be able to
/// publish a replacement write worker after quiesce has observed no live handles.
#[tokio::test]
async fn tenant_quiesce_retire_load_that_raced_the_fence() {
    let temp_dir = TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(temp_dir.path()));
    let tenant_id = "quiesce_load_handoff".to_string();

    manager.create_tenant(&tenant_id).unwrap();
    manager
        .add_documents_sync(
            &tenant_id,
            vec![write_queue_test_document("seed", "seed document")],
        )
        .await
        .unwrap();
    let initial_quiesce = manager.quiesce_tenant(&tenant_id).await.unwrap();
    drop(initial_quiesce);

    let (load_reached_handoff_tx, load_reached_handoff_rx) = mpsc::channel();
    let (release_load_tx, release_load_rx) = mpsc::channel();
    let release_load_rx = std::sync::Mutex::new(release_load_rx);
    let _hook = IndexManager::set_load_write_queue_checkpoint_hook_for_test({
        let tenant_id = tenant_id.clone();
        move |loaded_tenant| {
            if loaded_tenant == tenant_id {
                load_reached_handoff_tx.send(()).unwrap();
                release_load_rx.lock().unwrap().recv().unwrap();
            }
        }
    });

    let loading_manager = Arc::clone(&manager);
    let loading_tenant = tenant_id.clone();
    let (load_result_tx, load_result_rx) = mpsc::channel();
    let (release_load_runtime_tx, release_load_runtime_rx) = mpsc::channel();
    let load_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _runtime_guard = runtime.enter();
        let result = loading_manager.get_or_load(&loading_tenant);
        load_result_tx.send(result).unwrap();
        release_load_runtime_rx.recv().unwrap();
    });

    load_reached_handoff_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("load must pause after observing no publication fence");

    let (quiesce_result_tx, quiesce_result_rx) = mpsc::channel();
    let quiescing_manager = Arc::clone(&manager);
    let quiescing_tenant = tenant_id.clone();
    let quiesce_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(quiescing_manager.quiesce_tenant(&quiescing_tenant));
        quiesce_result_tx.send(result).ok();
    });
    std::thread::sleep(Duration::from_millis(50));
    if quiesce_result_rx.try_recv().is_ok() {
        release_load_tx.send(()).ok();
        release_load_runtime_tx.send(()).ok();
        load_thread.join().ok();
        panic!("quiesce must wait for the load handoff that already observed no fence");
    }

    release_load_tx.send(()).unwrap();
    load_result_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("load that raced the fence must finish")
        .expect("load that raced the fence must still return the tenant index");
    let quiesce = quiesce_result_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("quiesce must drain the worker created by the racing load")
        .unwrap();
    release_load_runtime_tx.send(()).unwrap();
    load_thread.join().unwrap();
    quiesce_thread.join().unwrap();

    assert!(
        !manager.write_queues.contains_key(&tenant_id),
        "load that raced the fence must not leave a replacement queue behind the guard"
    );
    assert!(
        !manager.write_task_handles.contains_key(&tenant_id),
        "load that raced the fence must not leave a replacement worker behind the guard"
    );

    drop(_hook);
    drop(quiesce);

    manager
        .add_documents_sync(
            &tenant_id,
            vec![write_queue_test_document("after", "after quiesce")],
        )
        .await
        .expect("admission must re-open after the quiesce guard drops");
    assert!(
        manager.write_task_handles.contains_key(&tenant_id),
        "first post-quiesce write must create the replacement worker"
    );
}

#[tokio::test]
async fn tenant_quiesce_does_not_cache_a_fenced_load() {
    let temp_dir = TempDir::new().unwrap();
    let manager = IndexManager::new(temp_dir.path());
    let tenant_id = "quiesce_fenced_load_cache".to_string();

    manager.create_tenant(&tenant_id).unwrap();
    manager
        .add_documents_sync(
            &tenant_id,
            vec![write_queue_test_document("before", "before publication")],
        )
        .await
        .unwrap();

    let quiesce = manager.quiesce_tenant(&tenant_id).await.unwrap();
    assert!(
        !manager.loaded.contains_key(&tenant_id),
        "quiesce must clear the pre-publication cached generation"
    );

    let _loaded_during_quiesce = manager
        .get_or_load(&tenant_id)
        .expect("reads must remain available while publication is fenced");
    assert_eq!(
        manager
            .search(&tenant_id, "", None, None, 10)
            .unwrap()
            .total,
        1,
        "the fenced read must still observe the on-disk generation"
    );
    assert!(
        !manager.loaded.contains_key(&tenant_id),
        "a fenced read must not republish the pre-publication index into the cache"
    );

    drop(quiesce);
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn tenant_quiesce_fenced_load_publishes_read_only_vector_runtime() {
    use usearch::ffi::MetricKind;

    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "quiesce_fenced_load_vectors".to_string();
    let tenant_path = temp_dir.path().join(&tenant_id);

    std::fs::create_dir_all(&tenant_path).unwrap();
    let schema = crate::index::schema::Schema::builder().build();
    let _index = crate::index::Index::create(&tenant_path, schema).unwrap();
    let settings = crate::index::settings::IndexSettings {
        embedders: Some(HashMap::from([(
            "default".to_string(),
            serde_json::json!({
                "source": "userProvided",
                "dimensions": 3
            }),
        )])),
        ..Default::default()
    };
    settings.save(tenant_path.join("settings.json")).unwrap();
    let mut vectors = crate::vector::index::VectorIndex::new(3, MetricKind::Cos).unwrap();
    vectors.add("before", &[1.0, 0.0, 0.0]).unwrap();
    vectors.save(&tenant_path.join("vectors")).unwrap();

    let manager = IndexManager::new(temp_dir.path());
    let quiesce = manager.quiesce_tenant(&tenant_id).await.unwrap();

    let _loaded_during_quiesce = manager
        .get_or_load(&tenant_id)
        .expect("reads must still load a quiesced tenant");
    assert!(
        !manager.loaded.contains_key(&tenant_id),
        "the fenced load must not publish the pre-publication Tantivy index"
    );
    let vector_index = manager
        .get_vector_index(&tenant_id)
        .expect("fenced loads must still publish read-only vector runtime");
    let vector_guard = vector_index.read().unwrap();
    assert_eq!(vector_guard.len(), 1);
    let results = vector_guard.search(&[1.0, 0.0, 0.0], 1).unwrap();
    assert_eq!(results[0].doc_id, "before");
    drop(vector_guard);

    drop(quiesce);
    assert!(
        manager.get_vector_index(&tenant_id).is_none(),
        "vector runtime loaded during quiesce must not survive after admission reopens"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial(publication_epoch_open_lock_file_checkpoint_hook)]
async fn tenant_quiesce_fence_acquisition_does_not_block_async_runtime() {
    let temp_dir = TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(temp_dir.path()));
    let tenant_id = "quiesce_blocking_fence".to_string();
    let expected_lock_path = temp_dir
        .path()
        .join(".publication/quiesce_blocking_fence/epoch.lock");

    manager.create_tenant(&tenant_id).unwrap();
    let (entered_lock_open_tx, entered_lock_open_rx) = tokio::sync::oneshot::channel();
    let entered_lock_open_tx = std::sync::Mutex::new(Some(entered_lock_open_tx));
    let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_waiting = Arc::clone(&waiting);
    let (release_lock_open_tx, release_lock_open_rx) = mpsc::channel();
    let release_lock_open_rx = std::sync::Mutex::new(release_lock_open_rx);
    let _hook = publication::set_publication_epoch_open_lock_file_checkpoint_hook_for_test(
        move |lock_path| {
            if lock_path == expected_lock_path {
                hook_waiting.store(true, std::sync::atomic::Ordering::SeqCst);
                entered_lock_open_tx
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
                let _ = release_lock_open_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20));
                hook_waiting.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        },
    );

    let quiescing_manager = Arc::clone(&manager);
    let quiescing_tenant = tenant_id.clone();
    let quiesce_task =
        tokio::spawn(async move { quiescing_manager.quiesce_tenant(&quiescing_tenant).await });
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(20), entered_lock_open_rx)
        .await
        .unwrap()
        .expect("quiesce must reach epoch.lock acquisition");
    assert!(
        waiting.load(std::sync::atomic::Ordering::SeqCst),
        "current-thread runtime must observe the quiesce fence before it is released"
    );
    eprintln!(
        "quiesce fence reached with runtime responsive: {:.6}s",
        started.elapsed().as_secs_f64()
    );
    release_lock_open_tx.send(()).unwrap();
    let quiesce = quiesce_task.await.unwrap().unwrap();
    drop(quiesce);
}

async fn recall_restricted_manager(attributes: &[&str]) -> (TempDir, Arc<IndexManager>) {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("restricted").unwrap();
    let settings = crate::index::settings::IndexSettings {
        searchable_attributes: Some(attributes.iter().map(|s| (*s).into()).collect()),
        ..Default::default()
    };
    settings
        .save(tmp.path().join("restricted/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("restricted");
    (tmp, manager)
}

#[tokio::test]
async fn recall_explicit_attributes_include_nested_parent_but_not_similar_prefix() {
    let (_tmp, manager) = recall_restricted_manager(&["author"]).await;
    manager
        .add_documents_sync(
            "restricted",
            vec![Document {
                id: "nested".into(),
                fields: [
                    (
                        "author".into(),
                        FieldValue::Object(
                            [("name".into(), FieldValue::Text("Ada Lovelace".into()))]
                                .into_iter()
                                .collect(),
                        ),
                    ),
                    ("authorship".into(), FieldValue::Text("excluded".into())),
                ]
                .into_iter()
                .collect(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        manager
            .search("restricted", "lovelace", None, None, 10)
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        manager
            .search("restricted", "excluded", None, None, 10)
            .unwrap()
            .total,
        0
    );
}

#[tokio::test]
async fn recall_explicit_attributes_comma_group_is_searchable_at_equal_rank() {
    let (_tmp, manager) = recall_restricted_manager(&["title,alternate_title"]).await;
    manager
        .add_documents_sync(
            "restricted",
            vec![Document {
                id: "grouped".into(),
                fields: [
                    ("title".into(), FieldValue::Text("alpine".into())),
                    (
                        "alternate_title".into(),
                        FieldValue::Text("mountain".into()),
                    ),
                ]
                .into_iter()
                .collect(),
            }],
        )
        .await
        .unwrap();
    for word in ["alpine", "mountain"] {
        assert_eq!(
            manager
                .search("restricted", word, None, None, 10)
                .unwrap()
                .total,
            1,
            "{word}"
        );
    }
    let paths = vec!["title".into(), "alternate_title".into(), "other".into()];
    let (selected, weights) = super::search_phases::build_searchable_paths_with_weights(
        &paths,
        Some(&["title,alternate_title".into()]),
    );
    assert_eq!(selected, ["title", "alternate_title"]);
    assert_eq!(weights, [1.0, 1.0]);
}

#[tokio::test]
async fn recall_explicit_attributes_do_not_fuzz_the_field_name() {
    let (_tmp, manager) = recall_restricted_manager(&["title"]).await;
    manager
        .add_documents_sync(
            "restricted",
            vec![Document {
                id: "excluded".into(),
                fields: [
                    ("title".into(), FieldValue::Text("unrelated".into())),
                    ("titel".into(), FieldValue::Text("waterproof".into())),
                ]
                .into_iter()
                .collect(),
            }],
        )
        .await
        .unwrap();
    for word in ["waterproof", "waterprof"] {
        assert_eq!(
            manager
                .search("restricted", word, None, None, 10)
                .unwrap()
                .total,
            0,
            "field-name typo leaked excluded field: {word}"
        );
    }
}

#[tokio::test]
async fn recall_default_attribute_criterion_is_disabled_in_final_ranking() {
    let (_tmp, manager) = recall_restricted_manager(&[]).await;
    for (id, path, popularity) in [("z_early", "brand", 10), ("a_late", "title", 90)] {
        manager
            .add_documents_sync(
                "restricted",
                vec![Document {
                    id: id.into(),
                    fields: [
                        (path.into(), FieldValue::Text("target".into())),
                        ("popularity".into(), FieldValue::Integer(popularity)),
                    ]
                    .into_iter()
                    .collect(),
                }],
            )
            .await
            .unwrap();
    }
    for custom in [None, Some(vec!["desc(popularity)".to_string()])] {
        let mut settings = crate::index::settings::IndexSettings {
            custom_ranking: custom,
            ..Default::default()
        };
        for generation in 0..3 {
            settings
                .save(_tmp.path().join("restricted/settings.json"))
                .unwrap();
            manager.invalidate_settings_cache("restricted");
            let result = manager
                .search("restricted", "target", None, None, 10)
                .unwrap();
            assert_eq!(
                result
                    .documents
                    .iter()
                    .map(|d| d.document.id.as_str())
                    .collect::<Vec<_>>(),
                if settings.custom_ranking.is_some() {
                    ["a_late", "z_early"]
                } else {
                    ["z_early", "a_late"]
                },
                "default ranking after write {generation}"
            );
            manager
                .add_documents_sync(
                    "restricted",
                    vec![Document {
                        id: format!(
                            "filler_{generation}_{:?}",
                            settings.custom_ranking.is_some()
                        ),
                        fields: [("title".into(), FieldValue::Text("unrelated".into()))]
                            .into_iter()
                            .collect(),
                    }],
                )
                .await
                .unwrap();
        }
        settings.searchable_attributes = Some(vec!["brand".into(), "title".into()]);
        settings
            .save(_tmp.path().join("restricted/settings.json"))
            .unwrap();
        manager.invalidate_settings_cache("restricted");
        let result = manager
            .search("restricted", "target", None, None, 10)
            .unwrap();
        assert_eq!(
            result.documents[0].document.id, "z_early",
            "explicit attribute priority must still work"
        );
    }
}

#[tokio::test]
async fn recall_grouped_attributes_tie_before_custom_ranking() {
    let (tmp, manager) = recall_restricted_manager(&["title,alternate_title"]).await;
    let settings = crate::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title,alternate_title".into()]),
        custom_ranking: Some(vec!["desc(popularity)".into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join("restricted/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("restricted");
    // Same inter-term proximity, different absolute position. The second path
    // must win via custom ranking because both paths have equal attribute rank.
    for (id, path, text, popularity) in [
        (
            "favorite",
            "alternate_title",
            "padding target alpha beta",
            90,
        ),
        ("other", "title", "target alpha beta", 10),
    ] {
        manager
            .add_documents_sync(
                "restricted",
                vec![Document {
                    id: id.into(),
                    fields: [
                        (path.into(), FieldValue::Text(text.into())),
                        ("popularity".into(), FieldValue::Integer(popularity)),
                    ]
                    .into_iter()
                    .collect(),
                }],
            )
            .await
            .unwrap();
    }
    for query in ["target", "alpha beta"] {
        let result = manager.search("restricted", query, None, None, 10).unwrap();
        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.document.id.as_str())
                .collect::<Vec<_>>(),
            ["favorite", "other"],
            "grouped attributes ignore absolute position, preserving custom ties: {query}"
        );
    }
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn review_ha_reopen_after_quiesce_uses_single_load_owner() {
    let server = wiremock::MockServer::start().await;
    crate::index::ha_log::tests::mock_empty_listing(&server).await;
    let _access = TestEnvVarGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = TestEnvVarGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _env = [
        ("FLAPJACK_HA_S3_LOG", "1"),
        ("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"reader-owner"}"#),
        ("FLAPJACK_S3_BUCKET", "local-test"),
        ("FLAPJACK_S3_REGION", "us-east-1"),
        ("FLAPJACK_HA_S3_PREFIX", ""),
    ]
    .into_iter()
    .map(|(key, value)| TestEnvVarGuard::set(key, value))
    .collect::<Vec<_>>();
    let _endpoint = TestEnvVarGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let tmp = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("docs").unwrap();
    manager
        .enable_ha_log(
            crate::index::ha_log::HaLogConfig::from_env()
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
    drop(manager.quiesce_tenant(&"docs".to_owned()).await.unwrap());
    assert!(!manager.loaded.contains_key("docs"));
    let lock = Arc::new(std::sync::Mutex::new(()));
    manager
        .tenant_load_locks
        .insert("docs".into(), lock.clone());
    let guard = lock.lock().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let worker_manager = manager.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _runtime = runtime.enter();
        send.send(worker_manager.create_tenant("docs")).unwrap();
    });
    let bypassed_owner = receive.recv_timeout(Duration::from_millis(100)).is_ok();
    drop(guard);
    worker.join().unwrap();
    if !bypassed_owner {
        receive
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
    }
    manager.graceful_shutdown().await;
    assert!(
        !bypassed_owner,
        "HA create reopened and published a reader outside the canonical load lock"
    );
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn ha_fenced_cold_read_finishing_after_quiesce_refuses_admission_as_paused() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    crate::index::ha_log::tests::mock_empty_listing(&server).await;
    let objects = Arc::new(std::sync::Mutex::new(HashMap::<String, Vec<u8>>::new()));
    let put_objects = Arc::clone(&objects);
    Mock::given(method("PUT"))
        .respond_with(move |request: &wiremock::Request| {
            let mut objects = put_objects.lock().unwrap();
            if objects.contains_key(request.url.path()) {
                return ResponseTemplate::new(412);
            }
            objects.insert(request.url.path().to_owned(), request.body.clone());
            ResponseTemplate::new(200)
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(move |request: &wiremock::Request| {
            match objects.lock().unwrap().get(request.url.path()) {
                Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                None => ResponseTemplate::new(404),
            }
        })
        .with_priority(10)
        .mount(&server)
        .await;
    let _env = [
        ("AWS_ACCESS_KEY_ID", "local-test"),
        ("AWS_SECRET_ACCESS_KEY", "local-test"),
        ("FLAPJACK_HA_S3_LOG", "1"),
        (
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"docs":"cold-admission"}"#,
        ),
        ("FLAPJACK_S3_BUCKET", "local-test"),
        ("FLAPJACK_S3_REGION", "us-east-1"),
        ("FLAPJACK_HA_S3_PREFIX", ""),
    ]
    .into_iter()
    .map(|(key, value)| TestEnvVarGuard::set(key, value))
    .collect::<Vec<_>>();
    let _endpoint = TestEnvVarGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    manager
        .enable_ha_log(
            crate::index::ha_log::HaLogConfig::from_env()
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(manager
        .ha_log()
        .unwrap()
        .promote(&manager, "docs", 1)
        .await
        .unwrap());
    let quiesce = manager.quiesce_tenant(&"docs".to_owned()).await.unwrap();
    let stale_read = manager.get_or_load("docs").unwrap();
    assert!(!manager.loaded.contains_key("docs"));
    drop(quiesce);
    let tasks_before = manager.tasks.len();
    let error = manager
        .admit_loaded_documents_for_test(
            "docs",
            &stale_read,
            vec![Document::from_json(&serde_json::json!({"objectID":"not-admitted"})).unwrap()],
        )
        .unwrap_err();
    assert!(
        matches!(error, FlapjackError::IndexPaused(ref name) if name == "docs"),
        "{error}"
    );
    assert_eq!(
        manager.tasks.len(),
        tasks_before,
        "a stale read must not allocate an admission ticket"
    );
    assert!(!manager.write_queues.contains_key("docs"));
    let task = manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({"objectID":"accepted"})).unwrap()],
        )
        .await
        .unwrap();
    manager
        .ha_log()
        .unwrap()
        .confirm_task(&manager, &task.id)
        .await
        .unwrap();
    assert_eq!(manager.search("docs", "", None, None, 10).unwrap().total, 1);
    assert!(manager
        .get_document("docs", "not-admitted")
        .unwrap()
        .is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial]
async fn revision_queue_recreation_keeps_payload_memory_bounded() {
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let oplog = manager.get_or_create_oplog_result("docs").unwrap();
    // Keep 256 MiB of payload history on disk, with a small task-ID set.
    for batch in 0..64 {
        let rows:Vec<_>=(0..64).map(|number|("delete".to_string(),serde_json::json!({"objectID":format!("{batch}-{number}"),"_flapjack_task_id":format!("task-{batch}"),"padding":"x".repeat(65536)}))).collect();
        oplog.append_batch(&rows).unwrap();
    }
    crate::index::oplog::write_committed_seq(&root.path().join("docs"), 4096).unwrap();
    manager.drain_all_write_queues().await.unwrap();
    // Calibrate the meter against the broken materializing implementation.
    let (history, materialized_peak) = crate::test_memory::measure(|| oplog.read_since(0).unwrap());
    assert!(
        materialized_peak > 200 * 1024 * 1024,
        "negative control failed: {materialized_peak}"
    );
    drop(history);
    for flag in ["0", "1"] {
        let _flag = TestEnvVarGuard::set("FLAPJACK_HA_S3_LOG", flag);
        let (queue, peak) = crate::test_memory::measure(|| {
            manager.get_or_create_write_queue("docs", &index).unwrap()
        });
        assert!(
            peak < 64 * 1024 * 1024,
            "queue retained history: {peak} bytes; flag={flag}"
        );
        eprintln!("history materialization peak={materialized_peak}; queue recreation peak={peak}; flag={flag}");
        drop(queue);
        manager.drain_all_write_queues().await.unwrap();
    }
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial]
async fn revision_ha_reopen_skips_committed_history() {
    revision_ha_reopen_case(false).await;
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial]
async fn revision_ha_reopen_replays_only_uncommitted_suffix() {
    revision_ha_reopen_case(true).await;
}

#[cfg(feature = "s3-snapshots")]
async fn revision_ha_reopen_case(tail: bool) {
    let server = wiremock::MockServer::start().await;
    crate::index::ha_log::tests::mock_empty_listing(&server).await;
    let _access = TestEnvVarGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = TestEnvVarGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _flag = TestEnvVarGuard::set("FLAPJACK_HA_S3_LOG", "1");
    let _bucket = TestEnvVarGuard::set("FLAPJACK_S3_BUCKET", "local-test");
    let _region = TestEnvVarGuard::set("FLAPJACK_S3_REGION", "us-east-1");
    let _endpoint = TestEnvVarGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let _identities =
        TestEnvVarGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"other":"identity"}"#);
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    manager.create_tenant("other").unwrap();
    let oplog = manager.get_or_create_oplog_result("docs").unwrap();
    for segment in 0..4 {
        let rows: Vec<_> = (0..1000)
            .map(|number| {
                (
                    "delete".to_string(),
                    serde_json::json!({"objectID":format!("{segment}-{number}")}),
                )
            })
            .collect();
        oplog.append_batch(&rows).unwrap();
        oplog.rotate_segment_for_test().unwrap();
    }
    if tail {
        oplog.append_batch(&[("upsert".into(),serde_json::json!({"objectID":"tail","body":{"_id":"tail","value":"recovered"},"_flapjack_origin_seq":4001}))]).unwrap();
    }
    crate::index::oplog::write_committed_seq(&root.path().join("docs"), 4000).unwrap();
    manager
        .enable_ha_log(
            crate::index::ha_log::HaLogConfig::from_env()
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
    let guard = manager.quiesce_tenant(&"docs".to_string()).await.unwrap();
    drop(guard);
    let path = root.path().join("docs/oplog");
    crate::index::oplog::take_scan_rows_for_test(&path);
    manager.create_tenant("docs").unwrap();
    let scanned = crate::index::oplog::take_scan_rows_for_test(&path);
    let reopened = manager.get_existing_oplog("docs").unwrap().unwrap();
    let parsed = reopened.take_read_segments();
    eprintln!("reopen scan_existing rows={scanned}; bounded recovery segments={parsed}");
    assert_eq!(
        scanned,
        if tail { 4001 } else { 4000 },
        "count the open scan itself"
    );
    manager.graceful_shutdown().await;
    if tail {
        assert!(parsed <= 1, "reopen parsed committed history: {parsed}");
        assert_eq!(
            manager
                .get_document("docs", "tail")
                .unwrap()
                .unwrap()
                .fields
                .get("value"),
            Some(&crate::types::FieldValue::Text("recovered".into()))
        );
    } else {
        assert_eq!(parsed, 0, "reopen parsed committed history");
    }
}

#[test]
fn ascii_ranking_tokens_match_the_generic_unicode_path() {
    let ascii: String = (0..=127).map(char::from).collect();
    for keep in ["", "AaZz", "é"] {
        assert_eq!(
            tokenize_for_typo_bucket(&ascii, keep, &[]),
            tokenize_for_typo_bucket(&format!("\u{301}{ascii}"), keep, &[])
        );
    }
    assert_eq!(
        tokenize_for_typo_bucket("CAT", "", &[('c', "a b".into())]),
        vec!["a", "bat"]
    );
}

#[tokio::test]
async fn facet_rebuild_replays_durable_intent_after_restart() {
    let temp = TempDir::new().unwrap();
    let tenant = "facet_replay";
    let manager = IndexManager::new(temp.path());
    manager.create_tenant(tenant).unwrap();
    let mut doc = write_queue_test_document("kept", "running");
    doc.fields
        .insert("group".into(), FieldValue::Text("all".into()));
    manager
        .add_documents_sync(tenant, vec![doc.clone()])
        .await
        .unwrap();
    let stored_before = manager
        .get_document(tenant, "kept")
        .unwrap()
        .unwrap()
        .to_json();
    let quiesce = manager.quiesce_tenant(&tenant.to_owned()).await.unwrap();
    drop(quiesce);
    drop(manager);
    let requested = IndexSettings {
        attributes_for_faceting: vec!["group".into()],
        index_languages: vec!["en".into()],
        query_type: "prefixNone".into(),
        ..Default::default()
    };
    WriteAdmissionStore::open(temp.path(), tenant)
        .unwrap()
        .append_record(WriteAdmissionRecord::new(
            write_admission_ticket(tenant),
            format!("task_{tenant}_rebuild"),
            42,
            1,
            vec![WriteAction::RebuildFacets(Box::new(requested))],
        ))
        .unwrap();
    let restarted = IndexManager::new(temp.path());
    assert_eq!(
        restarted
            .get_document(tenant, "kept")
            .unwrap()
            .unwrap()
            .to_json(),
        stored_before
    );
    assert_eq!(
        restarted
            .get_settings(tenant)
            .unwrap()
            .attributes_for_faceting,
        vec!["group"]
    );
    assert_eq!(
        restarted.get_task("42").unwrap().status,
        TaskStatus::Succeeded
    );
    assert_eq!(tenant_admission_record_count(temp.path(), tenant), 0);
    assert_eq!(
        restarted
            .search(tenant, "run", None, None, 10)
            .unwrap()
            .total,
        1
    );
}

#[tokio::test]
async fn facet_rebuild_commit_failure_keeps_old_snapshot_and_fails_task() {
    let temp = TempDir::new().unwrap();
    let tenant = "facet_commit_failure";
    let manager = IndexManager::new(temp.path());
    manager.create_tenant(tenant).unwrap();
    let doc = write_queue_test_document("kept", "unchanged");
    manager
        .add_documents_sync(tenant, vec![doc.clone()])
        .await
        .unwrap();
    let stored_before = manager
        .get_document(tenant, "kept")
        .unwrap()
        .unwrap()
        .to_json();
    let _fault = crate::index::write_queue::fail_next_commit_for_test(tenant);
    let task = manager
        .rebuild_facets(
            tenant,
            IndexSettings {
                attributes_for_faceting: vec!["title".into()],
                index_languages: vec!["en".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(tokio::time::timeout(
        Duration::from_secs(2),
        manager.wait_for_facet_rebuild(&task.id)
    )
    .await
    .unwrap()
    .is_err());
    assert!(matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
    assert!(manager
        .get_settings(tenant)
        .unwrap()
        .attributes_for_faceting
        .is_empty());
    assert_eq!(
        manager
            .get_document(tenant, "kept")
            .unwrap()
            .unwrap()
            .to_json(),
        stored_before
    );
    assert_eq!(tenant_admission_record_count(temp.path(), tenant), 1);
    assert!(manager
        .get_settings(tenant)
        .unwrap()
        .index_languages
        .is_empty());
    let _ = manager.drain_all_write_queues().await;
    let index = manager.get_or_load(tenant).unwrap();
    let mut writer = index.writer().unwrap();
    let fresh = write_queue_test_document("after-failure", "running");
    writer
        .add_document(index.converter().to_tantivy(&fresh, None).unwrap())
        .unwrap();
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    let exact = IndexSettings {
        query_type: "prefixNone".into(),
        ..Default::default()
    };
    assert_eq!(
        manager
            .search_with_options(
                tenant,
                "run",
                &SearchOptions {
                    settings_override: Some(&exact),
                    typo_tolerance: Some(false),
                    ..Default::default()
                }
            )
            .unwrap()
            .total,
        0,
        "failed language rebuild must restore the writer's old tokenizer"
    );
}

#[tokio::test]
async fn clear_invalidates_preclear_write_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "clear-stale-admission";
    manager.create_tenant(tenant).unwrap();
    let target = publication::PublicationTarget::new(tenant).unwrap();
    let before = publication::capture_publication_epoch(tmp.path(), &target).unwrap();
    manager.clear_index_documents(tenant).await.unwrap();
    let stale = publication::try_validate_publication_epoch_admission(tmp.path(), &target, before);
    assert!(
        matches!(
            stale,
            Err(publication::PublicationEpochAdmissionError::Stale { .. })
        ),
        "a writer that captured the old reader must not be admitted after clear"
    );
    manager
        .add_documents_sync(
            tenant,
            vec![Document::from_json(
                &serde_json::json!({"objectID":"fresh","name":"new admission"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    assert!(manager.get_document(tenant, "fresh").unwrap().is_some());
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn delete_retirement_can_discard_a_poisoned_loader_mutex() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let tenant = "poisoned-delete";
    manager.create_tenant(tenant).unwrap();
    let lock = Arc::new(std::sync::Mutex::new(()));
    manager
        .tenant_load_locks
        .insert(tenant.to_owned(), Arc::clone(&lock));
    assert!(std::thread::spawn(move || {
        let _guard = lock.lock().unwrap();
        panic!("simulate a panicked loader");
    })
    .join()
    .is_err());
    manager
        .delete_tenant(&tenant.to_owned())
        .await
        .expect("deletion must discard poisoned runtime state");
    assert!(!root.path().join(tenant).exists());
    manager.create_tenant(tenant).unwrap();
    manager.unload_tenant(tenant);
    assert_eq!(
        manager
            .get_or_load(tenant)
            .unwrap()
            .reader()
            .searcher()
            .num_docs(),
        0
    );
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_retirement_policy_read_cannot_open_half_of_a_retired_name() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let tenant = "policy-delete";
    manager.create_tenant(tenant).unwrap();
    IndexSettings::default()
        .save(root.path().join(tenant).join("settings.json"))
        .unwrap();
    let (policy_tx, policy_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let (switch_notice_tx, switch_notice_rx) = mpsc::channel();
    let (switch_reader_tx, switch_reader_rx) = mpsc::channel();
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |name, phase| {
        if name != tenant {
            return;
        }
        if phase == "settings-before-policy-read" {
            policy_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        } else if phase == "delete-before-remove" {
            switch_notice_tx.send(()).unwrap();
            switch_reader_tx.send(()).unwrap();
        }
    }));
    let reading = Arc::clone(&manager);
    let reader = std::thread::spawn(move || {
        let policy = reading.try_get_settings(tenant);
        switch_reader_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        policy?;
        reading.get_or_load(tenant)
    });
    policy_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let deleting = Arc::clone(&manager);
    let delete = tokio::spawn(async move { deleting.delete_tenant(&tenant.to_owned()).await });
    // A serialized reader delays the switch; an unserialized one observes it
    // before its file open. Both schedules must end with the standard absence.
    let _ = switch_notice_rx.recv_timeout(Duration::from_secs(5));
    release_tx.send(()).unwrap();
    let result = reader.join().unwrap().map(|_| ());
    delete.await.unwrap().unwrap();
    assert!(
        matches!(result, Err(FlapjackError::TenantNotFound(_))),
        "policy/read race: {result:?}"
    );
    assert!(!root.path().join(tenant).exists());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_concurrent_deleters_share_one_committed_absence() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "concurrent-delete";
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    manager.set_analytics_collector(AnalyticsCollector::new(config.clone()));
    manager.create_tenant(name).unwrap();
    let analytics = config.target_artifact_paths(name).index_root;
    std::fs::create_dir_all(analytics.join("searches")).unwrap();
    std::fs::write(analytics.join("searches/old.parquet"), b"old").unwrap();
    let (first, second) = {
        let load = manager.tenant_load_lock(name);
        let loading = load.lock().unwrap();
        let (held, holds) = mpsc::channel();
        let (before, befores) = mpsc::channel();
        let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
            if tenant == name {
                if phase == "delete-holds-admission" {
                    held.send(()).unwrap();
                }
                if phase == "delete-before-quiesce" {
                    before.send(()).unwrap();
                }
            }
        }));
        let m = Arc::clone(&manager);
        let first = tokio::spawn(async move { m.delete_tenant(&name.to_owned()).await });
        holds.recv_timeout(Duration::from_secs(10)).unwrap();
        befores.recv_timeout(Duration::from_secs(10)).unwrap();
        let m = Arc::clone(&manager);
        let second = tokio::spawn(async move { m.delete_tenant(&name.to_owned()).await });
        befores.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(_hook);
        drop(loading);
        (first, second)
    };
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert!(!root.path().join(name).exists());
    assert!(!analytics.exists());
    let target = publication::PublicationTarget::new(name).unwrap();
    assert!(!publication::analytics_purge_is_pending(root.path(), &target).unwrap());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_recreation_while_erase_waits_keeps_new_generation() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "recreate-during-erase";
    manager.create_tenant(name).unwrap();
    let (held, holds) = mpsc::channel();
    let (resume, releases) = mpsc::channel();
    let releases = std::sync::Mutex::new(releases);
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
        if tenant == name && phase == "delete-before-remove" {
            held.send(()).unwrap();
            releases
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        }
    }));
    let m = Arc::clone(&manager);
    let deleting = tokio::spawn(async move { m.delete_tenant(&name.to_owned()).await });
    holds.recv_timeout(Duration::from_secs(10)).unwrap();
    let recreated = manager.create_tenant(name);
    deleting.await.unwrap().unwrap();
    recreated.expect("durable retirement must release the live name before erasure");
    manager
        .add_documents_sync(
            name,
            vec![Document::from_json(
                &serde_json::json!({"objectID":"new","title":"new generation"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    assert!(manager.get_document(name, "new").unwrap().is_some());
    manager.delete_tenant(&name.to_owned()).await.unwrap();
    holds.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(
        std::fs::read_dir(root.path().join(".retired_indexes"))
            .unwrap()
            .count(),
        2,
        "both old generations must have independent cleanup paths"
    );
    manager.create_tenant(name).unwrap();
    manager
        .add_documents_sync(
            name,
            vec![Document::from_json(&serde_json::json!({"objectID":"third"})).unwrap()],
        )
        .await
        .unwrap();
    resume.send(()).unwrap();
    resume.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_dir(root.path().join(".retired_indexes"))
        .unwrap()
        .next()
        .is_some()
    {
        assert!(
            Instant::now() < deadline,
            "old generation cleanup did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(manager.get_document(name, "third").unwrap().is_some());
    drop(_hook);
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn delete_review_postcommit_analytics_failure_allows_recreate_and_restart() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "postcommit-recreate";
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant(name).unwrap();
    let analytics = config.target_artifact_paths(name).index_root;
    std::fs::create_dir_all(analytics.join("searches")).unwrap();
    std::fs::write(analytics.join("searches/old.parquet"), b"old").unwrap();
    collector.fail_next_quarantine_remove_for_test();
    manager.delete_tenant(&name.to_owned()).await.unwrap();
    manager
        .create_tenant(name)
        .expect("committed erasure failure must not block recreation");
    manager
        .add_documents_sync(
            name,
            vec![Document::from_json(&serde_json::json!({"objectID":"new"})).unwrap()],
        )
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);
    let restored = IndexManager::new(root.path());
    restored.set_analytics_collector(AnalyticsCollector::new(config));
    restored.repair_publications_before_serve().unwrap();
    assert!(restored.get_document(name, "new").unwrap().is_some());
    let retired = root.path().join(".retired_indexes");
    assert!(!retired.exists() || std::fs::read_dir(retired).unwrap().next().is_none());
    restored.graceful_shutdown().await;
}

#[path = "delete_retirement_review_tests.rs"]
mod delete_retirement_review_tests;

#[path = "backpressure_idle_tests.rs"]
mod idle_write_tests;

#[path = "move_source_retirement_tests.rs"]
mod move_source_retirement_tests;

#[path = "poisoned_facet_replay_tests.rs"]
mod poisoned_facet_replay_tests;

#[path = "lifecycle_move_tests.rs"]
mod lifecycle_move_tests;

#[path = "publication_startup_tests.rs"]
mod publication_startup_tests;

#[path = "deleted_index_hold_tests.rs"]
mod deleted_index_hold_tests;

#[path = "load_tests.rs"]
mod load_tests;

#[path = "write_to_missing_index_tests.rs"]
mod write_to_missing_index_tests;

#[path = "publication_gap_event_tests.rs"]
mod publication_gap_event_tests;
#[path = "publication_gap_tests.rs"]
mod publication_gap_tests;

#[path = "poison_record_replay_tests.rs"]
mod poison_record_replay_tests;

#[path = "distinct_group_tests.rs"]
mod distinct_group_tests;

#[path = "distinct_bench.rs"]
mod distinct_bench;

#[path = "browse_bench.rs"]
mod browse_bench;

#[path = "client_task_measure_tests.rs"]
mod client_task_measure_tests;

#[path = "client_task_floor_tests.rs"]
mod client_task_floor_tests;

#[path = "format_gate_tests.rs"]
mod format_gate_tests;
