//! Exercise the shared importer with genuinely admitted, unconsumed batches.
use super::bulk_build::{DocumentWaitTestHooks, ObservationGate};
use super::import::{
    import_from_admitted_source_with_test_hooks, ImportTestHooks, SourceImportRequest,
};
use super::source_test_support::ScriptedSourceReader;
use super::spool::{
    AsyncMigrationPublicationSemantic, MigrationDisposition, SpoolLimits, SpoolStore,
};
use super::{
    AsyncMigrationSourceProvider as Provider, MigrateError, MigrateFromAlgoliaResponse,
    MigrationPublicationMode,
};
use crate::api_profile::ApiProfile;
use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
use flapjack::index::manager::replacement_overlay_test_support::{
    before_http_commit, hold_http_queue, HttpQueueHold,
};
use flapjack::IndexManager;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::{mpsc, Notify};
use uuid::Uuid;

struct HeldBatch {
    manager: Arc<IndexManager>,
    tenant: String,
    hold: HttpQueueHold,
}

struct ImportRun {
    _root: TempDir,
    manager: Arc<IndexManager>,
    spool: SpoolStore,
    job_id: Uuid,
    target: String,
    ready: mpsc::UnboundedReceiver<HeldBatch>,
    timed_out: Arc<Notify>,
    admissions: Arc<AtomicUsize>,
    settle_expiry: Arc<Notify>,
    observation_gate: Arc<ObservationGate>,
    result: Option<
        tokio::task::JoinHandle<Result<axum::Json<MigrateFromAlgoliaResponse>, MigrateError>>,
    >,
}

fn source(provider: Provider) -> ScriptedSourceReader {
    let mut reader =
        ScriptedSourceReader::new("LOCALWAITTEST", "source_records").reporting_provider(provider);
    let record = super::algolia_client::AlgoliaIndexRecord {
        name: "source_records".into(),
        entries: 3,
        updated_at: "2026-12-10T20:00:00Z".into(),
        pending_task: false,
    };
    let settings = match provider {
        Provider::Typesense => json!({"fields":[{"name":"title","type":"string"}]}),
        _ => json!({"searchableAttributes":["title"]}),
    };
    let docs = vec![vec![
        json!({"objectID":"a","title":"alpha"}),
        json!({"objectID":"b","title":"beta"}),
        json!({"objectID":"c","title":"gamma"}),
    ]];
    reader.push_quiescent(record.clone());
    reader.push_pass(settings.clone(), docs.clone(), vec![], vec![]);
    reader.push_pass(settings, docs, vec![], vec![]);
    reader.push_quiescent(record);
    reader
}

impl ImportRun {
    fn start(provider: Provider, label: &str) -> Self {
        Self::at(TempDir::new().unwrap(), provider, label, true)
    }

    fn at(root: TempDir, provider: Provider, label: &str, asynchronous: bool) -> Self {
        let manager = IndexManager::new(root.path());
        let spool = SpoolStore::new(root.path(), SpoolLimits::default()).unwrap();
        let target = format!("wait-{label}-{provider:?}").to_lowercase();
        let job_id = Uuid::new_v4();
        if asynchronous {
            spool
                .create_async_migration_admission_for_provider_owner(
                    job_id,
                    &target,
                    None,
                    provider,
                    AsyncMigrationPublicationSemantic::CreateOnly,
                    None,
                )
                .unwrap();
        } else {
            spool.create_migration_phase(job_id).unwrap();
        }
        let (sender, ready) = mpsc::unbounded_channel();
        let admissions = Arc::new(AtomicUsize::new(0));
        let counted = admissions.clone();
        let timed_out = Arc::new(Notify::new());
        let observed = timed_out.clone();
        let timeout_admissions = admissions.clone();
        let observation_gate = Arc::new(ObservationGate::default());
        let block_on_timeout = (label == "cancel-wait").then(|| observation_gate.clone());
        let settle_expiry = Arc::new(Notify::new());
        let admission_root = manager.base_path.clone();
        let admission_target = target.clone();
        let staging_root = Arc::new(Mutex::new(None));
        let recorded_staging_root = staging_root.clone();
        let hooks = ImportTestHooks::default().with_document_wait(DocumentWaitTestHooks {
            before_admission: Arc::new(move |manager, tenant| {
                *recorded_staging_root.lock().unwrap() = Some(manager.base_path.clone());
                let batch_number = counted.fetch_add(1, Ordering::SeqCst) + 1;
                if batch_number == 2 {
                    maybe_crash_at_window(
                        "before-admission",
                        &admission_root,
                        &manager.base_path,
                        job_id,
                        &admission_target,
                        None,
                        manager.tenant_tasks_snapshot_for_test(tenant).len(),
                    );
                    let hold = hold_http_queue(manager, tenant, false);
                    assert!(sender
                        .send(HeldBatch {
                            manager: manager.clone(),
                            tenant: tenant.into(),
                            hold
                        })
                        .is_ok());
                }
            }),
            on_timeout: Arc::new(move || {
                if timeout_admissions.load(Ordering::SeqCst) == 2 {
                    if let Some(gate) = &block_on_timeout {
                        gate.blocked.store(true, Ordering::SeqCst);
                    }
                    observed.notify_one();
                }
            }),
            observation_timeout: Duration::from_millis(500),
            settle_expiry: Some(settle_expiry.clone()),
            observation_gate: Some(observation_gate.clone()),
        });
        let completed_root = manager.base_path.clone();
        let completed_target = target.clone();
        let completed_admissions = admissions.clone();
        let hooks = hooks.with_after_document_batch_write(move |task| {
            maybe_crash_at_window(
                "between-batches",
                &completed_root,
                staging_root.lock().unwrap().as_ref().unwrap(),
                job_id,
                &completed_target,
                Some(task.numeric_id),
                completed_admissions.load(Ordering::SeqCst),
            );
        });
        let owner = manager.clone();
        let request = SourceImportRequest {
            profile: ApiProfile::Full,
            expected_provider: provider,
            target_index: target.clone(),
            publication_mode: MigrationPublicationMode::CreateOnly,
        };
        let result = tokio::spawn(async move {
            import_from_admitted_source_with_test_hooks(
                &owner,
                job_id,
                request,
                &mut source(provider),
                hooks,
            )
            .await
        });
        Self {
            _root: root,
            manager,
            spool,
            job_id,
            target,
            ready,
            timed_out,
            admissions,
            settle_expiry,
            observation_gate,
            result: Some(result),
        }
    }

    async fn held_after_timeout(&mut self) -> HeldBatch {
        let held = tokio::time::timeout(Duration::from_secs(10), self.ready.recv())
            .await
            .unwrap();
        let Some(held) = held else {
            panic!(
                "import ended before the held batch: {:?}",
                self.finish().await
            );
        };
        tokio::time::timeout(Duration::from_secs(10), self.timed_out.notified())
            .await
            .unwrap();
        assert_eq!(
            self.admissions.load(Ordering::SeqCst),
            2,
            "the same admitted batch must never be resent"
        );
        assert_eq!(
            held.manager
                .tenant_tasks_snapshot_for_test(&held.tenant)
                .len(),
            2
        );
        held
    }

    async fn finish(&mut self) -> Result<axum::Json<MigrateFromAlgoliaResponse>, MigrateError> {
        tokio::time::timeout(Duration::from_secs(10), self.result.take().unwrap())
            .await
            .unwrap()
            .unwrap()
    }

    fn assert_unpublished(&self) {
        assert!(!self.manager.base_path.join(&self.target).exists());
        assert_eq!(
            self.spool
                .read_migration_phase(self.job_id)
                .unwrap()
                .disposition,
            MigrationDisposition::Failed
        );
    }
}

const CRASH_PARENT: &str = "FJ_ENGINE2_IMPORT_CRASH_PARENT";

async fn exit_during_import_wait(parent: &std::path::Path) -> ! {
    let root = tempfile::tempdir_in(parent).unwrap();
    let asynchronous = std::env::var("FJ_ENGINE2_IMPORT_CRASH_MODE").unwrap() == "async";
    let mut run = ImportRun::at(root, Provider::Algolia, "restart", asynchronous);
    let held = run.held_after_timeout().await;
    let task = held
        .manager
        .tenant_tasks_snapshot_for_test(&held.tenant)
        .into_iter()
        .max_by_key(|task| task.numeric_id)
        .unwrap();
    let window = std::env::var("FJ_ENGINE2_IMPORT_CRASH_WINDOW").unwrap();
    if matches!(window.as_str(), "terminal-stalled" | "terminal-cancelled") {
        if window == "terminal-cancelled" {
            run.spool.request_migration_cancel(run.job_id).unwrap();
        } else {
            run.settle_expiry.notify_one();
        }
        let error = run.finish().await.unwrap_err();
        assert_eq!(
            error.1 .0["code"],
            if window == "terminal-cancelled" {
                super::MIGRATION_CANCELLED_CODE
            } else {
                "import_stalled_outcome_unknown"
            }
        );
        let checkpoint = run.spool.pending_import_batch(run.job_id).unwrap().unwrap();
        let paths = flapjack::index::manager::publication::PublicationPaths::new(
            &run.manager.base_path,
            &checkpoint.target,
            &checkpoint.transaction_id,
        );
        let namespace = paths.staging.parent().unwrap();
        // The original admitted queue stays held until process::exit (which
        // runs no destructors), so detached writer cleanup cannot finish.
        std::fs::create_dir_all(namespace).unwrap();
        std::fs::write(namespace.join("late-writer-residue"), b"owned test residue").unwrap();
    }
    write_crash_evidence(
        parent,
        &run.manager.base_path,
        &held.manager.base_path,
        run.job_id,
        &run.target,
        Some(task.numeric_id),
        2,
    )
}

fn maybe_crash_at_window(
    window: &str,
    root: &std::path::Path,
    private: &std::path::Path,
    job: Uuid,
    target: &str,
    task: Option<i64>,
    admissions: usize,
) {
    if let Some(parent) = std::env::var_os(CRASH_PARENT)
        .filter(|_| std::env::var("FJ_ENGINE2_IMPORT_CRASH_WINDOW").as_deref() == Ok(window))
    {
        write_crash_evidence(
            std::path::Path::new(&parent),
            root,
            private,
            job,
            target,
            task,
            admissions,
        );
    }
}

fn write_crash_evidence(
    parent: &std::path::Path,
    root: &std::path::Path,
    private: &std::path::Path,
    job: Uuid,
    target: &str,
    task: Option<i64>,
    admissions: usize,
) -> ! {
    std::fs::write(
        parent.join("crashed-import.json"),
        serde_json::to_vec(&json!({
            "root":root,"job":job,"taskID":task,"target":target,"private":private,
            "admissions":admissions
        }))
        .unwrap(),
    )
    .unwrap();
    std::process::exit(91)
}

fn run_crashing_child(parent: &std::path::Path, test_name: &str, mode: &str) {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name])
        .env(CRASH_PARENT, parent)
        .env("FJ_ENGINE2_IMPORT_CRASH_MODE", mode)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(
                status.code(),
                Some(91),
                "the child must die in the real pending wait"
            );
            return;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("owned import-crash child exceeded its deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn import_wait_restart_mid_wait_reports_unknown_discards_stage_and_starts_zero() {
    assert_restart_window("mid-wait").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn import_restart_crash_just_before_admission_records_no_task_and_starts_zero() {
    assert_restart_window("before-admission").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn import_restart_crash_between_batches_fails_closed_without_resend_or_success() {
    assert_restart_window("between-batches").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn import_restart_after_stalled_job_before_writer_exit_removes_residue() {
    assert_restart_window("terminal-stalled").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn import_restart_after_cancelled_job_before_writer_exit_removes_residue() {
    assert_restart_window("terminal-cancelled").await;
}

#[allow(clippy::await_holding_lock)]
async fn assert_restart_window(window: &str) {
    let test_name = std::thread::current().name().unwrap().to_owned();
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    let _window = EnvVarRestoreGuard::set("FJ_ENGINE2_IMPORT_CRASH_WINDOW", window);
    if let Some(parent) = std::env::var_os(CRASH_PARENT) {
        exit_during_import_wait(std::path::Path::new(&parent)).await;
    }
    for mode in ["async", "sync"] {
        assert_restart_mode(window, &test_name, mode).await;
    }
}

async fn assert_restart_mode(window: &str, test_name: &str, mode: &str) {
    let parent = TempDir::new().unwrap();
    run_crashing_child(parent.path(), test_name, mode);
    let info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(parent.path().join("crashed-import.json")).unwrap())
            .unwrap();
    let manager = IndexManager::new(info["root"].as_str().unwrap());
    let spool = SpoolStore::new(&manager.base_path, SpoolLimits::default()).unwrap();
    let job = Uuid::parse_str(info["job"].as_str().unwrap()).unwrap();
    let pending = assert_restart_checkpoint(window, &spool, job, &info);
    let transaction = flapjack::index::manager::publication::PublicationPaths::new(
        &manager.base_path,
        &pending.target,
        &pending.transaction_id,
    );
    assert!(transaction.staging.parent().unwrap().exists());
    let metadata = spool.read_async_migration_metadata_if_exists(job).unwrap();
    let before_phase = spool.read_migration_phase(job).unwrap();
    let reports = manager.repair_publications_before_serve().unwrap();
    let runner = super::job_runner::MigrationJobRunner::new(manager.clone(), None, 2);
    let recovery = runner.recover_async_jobs_before_serve(&reports).await;
    let phase = spool.read_migration_phase(job).unwrap();
    assert!(
        spool.pending_import_batch(job).unwrap().is_none(),
        "recovery clears the aborted checkpoint"
    );
    assert!(
        !transaction.staging.parent().unwrap().exists(),
        "recovery removes the entire private transaction namespace"
    );
    recovery.expect("restart must settle the interrupted wait, not fail startup");
    assert_recovered_restart_phase(window, &phase, &before_phase);
    if let Some(metadata) = metadata {
        let status = super::AsyncMigrationStatusResponse::with_metadata_and_resume_handle(
            phase, &metadata, None,
        );
        assert_eq!(
            status.resumable,
            if window == "terminal-cancelled" {
                None
            } else {
                Some(false)
            }
        );
    }
    let target = info["target"].as_str().unwrap().to_owned();
    assert!(
        !std::path::Path::new(info["private"].as_str().unwrap()).exists(),
        "{mode} restart must discard its private generation"
    );
    assert!(!manager.base_path.join(&target).exists());
    let request = SourceImportRequest {
        profile: ApiProfile::Full,
        expected_provider: Provider::Algolia,
        target_index: target.clone(),
        publication_mode: MigrationPublicationMode::CreateOnly,
    };
    let result = super::import::import_from_source_with_test_hooks(
        &manager,
        request,
        &mut source(Provider::Algolia),
        ImportTestHooks::default(),
    )
    .await;
    assert!(
        result.is_ok(),
        "a fresh import starts from zero: {result:?}"
    );
    assert_eq!(manager.tenant_durable_doc_count(&target).unwrap(), 3);
    manager.graceful_shutdown().await;
}

fn assert_restart_checkpoint(
    window: &str,
    spool: &SpoolStore,
    job: Uuid,
    info: &serde_json::Value,
) -> super::document_write::PendingImportCheckpoint {
    let pending = spool
        .pending_import_batch(job)
        .unwrap()
        .expect("checkpoint lasts through staging");
    assert_eq!(pending.batch.batch_number, 2);
    assert_eq!(
        json!(pending.batch.task_id),
        if window == "between-batches" {
            json!(null)
        } else {
            info["taskID"].clone()
        }
    );
    assert_eq!(
        info["admissions"],
        if window == "mid-wait" || window.starts_with("terminal-") {
            2
        } else {
            1
        }
    );
    pending
}

fn assert_recovered_restart_phase(
    window: &str,
    phase: &super::spool::MigrationPhaseRecord,
    before_phase: &super::spool::MigrationPhaseRecord,
) {
    if window.starts_with("terminal-") {
        assert_eq!(
            serde_json::to_value(phase).unwrap(),
            serde_json::to_value(before_phase).unwrap(),
            "finished job status must not be rewritten by residue cleanup"
        );
    }
    if window == "terminal-cancelled" {
        assert_eq!(phase.disposition, MigrationDisposition::Cancelled);
    } else {
        assert_eq!(phase.disposition, MigrationDisposition::Failed);
        assert_eq!(
            phase.failure_diagnostics[0].code,
            "import_stalled_outcome_unknown"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn import_wait_late_publish_continues_without_duplicates_for_every_provider() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    for provider in [
        Provider::Algolia,
        Provider::Meilisearch,
        Provider::Typesense,
    ] {
        let mut run = ImportRun::start(provider, "publish");
        let mut held = run.held_after_timeout().await;
        assert_eq!(
            held.manager.tenant_durable_doc_count(&held.tenant).unwrap(),
            1
        );
        let resumed = held.hold.try_resume_admitted().await;
        drop(held);
        let result = run.finish().await;
        assert!(
            result.is_ok(),
            "one slow batch must not fail the import: {result:?}"
        );
        assert!(resumed);
        assert_eq!(run.admissions.load(Ordering::SeqCst), 3);
        assert_eq!(
            run.manager.tenant_durable_doc_count(&run.target).unwrap(),
            3,
            "insert-only resends must not duplicate records"
        );
        assert!(
            run.spool
                .pending_import_batch(run.job_id)
                .unwrap()
                .is_none(),
            "successful journaled publication clears its checkpoint"
        );
        run.manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn import_wait_late_failure_stops_without_resend_or_silent_gap() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    let mut run = ImportRun::start(Provider::Algolia, "failed");
    let mut held = run.held_after_timeout().await;
    let task = held
        .manager
        .tenant_tasks_snapshot_for_test(&held.tenant)
        .into_iter()
        .max_by_key(|t| t.numeric_id)
        .unwrap();
    let _fault = held.manager.fail_next_commit_for_test(&held.tenant);
    let _ = held.hold.try_resume_admitted().await;
    drop(held);
    let error = run.finish().await.unwrap_err();
    assert_eq!(error.1 .0["code"], "import_batch_failed", "{error:?}");
    assert_eq!(error.1 .0["batchNumber"], 2);
    assert_eq!(error.1 .0["taskID"], task.numeric_id);
    assert_eq!(run.admissions.load(Ordering::SeqCst), 2);
    run.assert_unpublished();
    run.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn import_wait_bound_reports_named_unknown_state_and_exact_batch_task() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    let mut run = ImportRun::start(Provider::Algolia, "bound");
    let held = run.held_after_timeout().await;
    let task = held
        .manager
        .tenant_tasks_snapshot_for_test(&held.tenant)
        .into_iter()
        .max_by_key(|t| t.numeric_id)
        .unwrap();
    run.settle_expiry.notify_one();
    let error = run.finish().await.unwrap_err();
    drop(held);
    assert_eq!(
        error.1 .0["code"], "import_stalled_outcome_unknown",
        "{error:?}"
    );
    assert_eq!(error.1 .0["batchNumber"], 2);
    assert_eq!(error.1 .0["taskID"], task.numeric_id);
    run.assert_unpublished();
    let phase = run.spool.read_migration_phase(run.job_id).unwrap();
    assert_eq!(
        phase.failure_diagnostics[0].code,
        "import_stalled_outcome_unknown"
    );
    assert!(phase.failure_diagnostics[0]
        .message
        .contains(&task.numeric_id.to_string()));
    run.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn import_wait_cancel_interrupts_the_admitted_batch_wait() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    let mut run = ImportRun::start(Provider::Algolia, "cancel-wait");
    let held = run.held_after_timeout().await;
    tokio::time::timeout(
        Duration::from_secs(10),
        run.observation_gate.entered.notified(),
    )
    .await
    .unwrap();
    // The observation cannot finish and the injected settlement bound is never
    // expired: cancellation itself must interrupt this pending wait.
    run.spool.request_migration_cancel(run.job_id).unwrap();
    let mut task = run.result.take().unwrap();
    let interrupted = tokio::time::timeout(Duration::from_secs(10), &mut task).await;
    if interrupted.is_err() {
        // Release only to clean up the failed regression; never retry the job.
        run.observation_gate.release.notify_one();
        run.settle_expiry.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        panic!("cancellation did not interrupt the pending observation");
    }
    let error = interrupted.unwrap().unwrap().unwrap_err();
    assert_eq!(
        error.1 .0["code"],
        super::MIGRATION_CANCELLED_CODE,
        "{error:?}"
    );
    assert_eq!(run.admissions.load(Ordering::SeqCst), 2);
    assert_eq!(
        run.spool
            .read_migration_phase(run.job_id)
            .unwrap()
            .disposition,
        MigrationDisposition::Cancelled
    );
    assert!(!run.manager.base_path.join(&run.target).exists());
    drop(held);
    run.manager.graceful_shutdown().await;
}

struct ReleaseCommit(Arc<(Mutex<bool>, Condvar)>);

impl ReleaseCommit {
    fn release(&self) {
        let (released, signal) = &*self.0;
        *released.lock().unwrap() = true;
        signal.notify_all();
    }
}

impl Drop for ReleaseCommit {
    fn drop(&mut self) {
        self.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn import_wait_aborted_folder_is_removed_after_old_writer_exits() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _batch = EnvVarRestoreGuard::set("FLAPJACK_BULK_BUILD_DOCUMENT_CHECKPOINT_INTERVAL", "1");
    let mut run = ImportRun::start(Provider::Algolia, "cleanup-wait");
    let mut held = run.held_after_timeout().await;
    let checkpoint = run.spool.pending_import_batch(run.job_id).unwrap().unwrap();
    let paths = flapjack::index::manager::publication::PublicationPaths::new(
        &run.manager.base_path,
        &checkpoint.target,
        &checkpoint.transaction_id,
    );
    let namespace = paths.staging.parent().unwrap().to_owned();
    let release = ReleaseCommit(Arc::new((Mutex::new(false), Condvar::new())));
    let gate = release.0.clone();
    let reached = Arc::new(Notify::new());
    let observed = reached.clone();
    let _commit_hook = before_http_commit(
        &held.tenant,
        Arc::new(move |_| {
            observed.notify_one();
            let (released, signal) = &*gate;
            let mut released = released.lock().unwrap();
            while !*released {
                released = signal.wait(released).unwrap();
            }
        }),
    );
    let old_manager = held.manager.clone();
    assert!(held.hold.try_resume_admitted().await);
    drop(held);
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .unwrap();
    run.settle_expiry.notify_one();
    let error = run.finish().await.unwrap_err();
    assert_eq!(error.1 .0["code"], "import_stalled_outcome_unknown");
    // The actual OS writer is blocked inside commit. Model residue left or
    // recreated after the parent's abort, then require cleanup after its exit.
    std::fs::create_dir_all(&namespace).unwrap();
    std::fs::write(namespace.join("late-writer-residue"), b"owned test residue").unwrap();
    assert!(namespace.exists());
    assert_eq!(run.admissions.load(Ordering::SeqCst), 2);
    release.release();
    tokio::time::timeout(
        Duration::from_secs(10),
        old_manager.drain_all_write_queues(),
    )
    .await
    .expect("owned worker must exit after release")
    .ok();
    tokio::time::timeout(Duration::from_secs(10), async {
        while namespace.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the aborted namespace must disappear after worker completion");
    run.assert_unpublished();
    run.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn import_checkpoint_covers_staging_before_first_document() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let spool = SpoolStore::new(root.path(), SpoolLimits::default()).unwrap();
    let job = Uuid::new_v4();
    spool.create_migration_phase(job).unwrap();
    spool
        .transition_migration_phase(job, super::spool::MigrationPhase::Exporting)
        .unwrap();
    let service = super::bulk_build::BulkBuildService::new(
        &manager,
        &spool,
        job,
        "before-first-document",
        Default::default(),
    );
    let publication = service.prepare_publication().unwrap();
    assert!(
        spool.pending_import_batch(job).unwrap().is_some(),
        "recovery ownership must precede the first private namespace"
    );
    let staging = service.create_staging(&publication).unwrap();
    let checkpoint = spool
        .pending_import_batch(job)
        .unwrap()
        .expect("staging creation persists recovery ownership");
    assert_eq!(checkpoint.target.as_str(), "before-first-document");
    assert_eq!(&checkpoint.transaction_id, publication.transaction_id());
    assert_eq!(checkpoint.batch.batch_number, 1);
    assert_eq!(checkpoint.batch.task_id, None);
    assert!(staging
        .manager()
        .tenant_tasks_snapshot_for_test(staging.tenant())
        .is_empty());
    staging.manager().graceful_shutdown().await;
    drop(staging);
    let reports = manager.repair_publications_before_serve().unwrap();
    let runner = super::job_runner::MigrationJobRunner::new(manager.clone(), None, 2);
    runner
        .recover_async_jobs_before_serve(&reports)
        .await
        .unwrap();
    assert_eq!(
        spool.read_migration_phase(job).unwrap().failure_diagnostics[0].code,
        "import_stalled_outcome_unknown"
    );
    assert!(spool.pending_import_batch(job).unwrap().is_none());
    assert!(!publication.paths().staging.parent().unwrap().exists());
    assert!(!manager.base_path.join("before-first-document").exists());
    manager.graceful_shutdown().await;
}
