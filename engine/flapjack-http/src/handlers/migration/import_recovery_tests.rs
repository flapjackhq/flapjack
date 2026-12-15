//! Durable restart windows around private import publication.
use super::*;
use crate::handlers::migration::bulk_build::BulkBuildService;
use crate::handlers::migration::document_write::{PendingImportBatch, PendingImportCheckpoint};
use crate::handlers::migration::spool::MigrationPhase;
use flapjack::index::manager::publication::{PreStagedPublication, PublicationTransactionId};
use tempfile::TempDir;

fn fixture(root: &TempDir) -> (Arc<IndexManager>, SpoolStore, Uuid) {
    let manager = IndexManager::new(root.path());
    let spool = SpoolStore::new(root.path(), SpoolLimits::default()).unwrap();
    let job = Uuid::new_v4();
    spool.create_migration_phase(job).unwrap();
    spool
        .transition_migration_phase(job, MigrationPhase::Exporting)
        .unwrap();
    (manager, spool, job)
}

#[tokio::test]
async fn import_recovery_checkpoint_failure_allocates_no_namespace() {
    let root = TempDir::new().unwrap();
    let (manager, spool, job) = fixture(&root);
    // A directory at the canonical checkpoint path makes atomic persistence fail.
    std::fs::create_dir(
        spool
            .job_dir(job)
            .join(super::super::spool::PENDING_IMPORT_BATCH_FILE),
    )
    .unwrap();
    let service = BulkBuildService::new(
        &manager,
        &spool,
        job,
        "checkpoint-failure",
        Default::default(),
    );
    let target = PublicationTarget::new("checkpoint-failure").unwrap();
    let paths = PublicationPaths::new(
        root.path(),
        &target,
        &PublicationTransactionId::new("probe").unwrap(),
    );
    assert!(
        service.prepare_publication().is_err(),
        "a failed recovery intent must refuse preparation"
    );
    assert!(
        !paths.staging.parent().unwrap().parent().unwrap().exists(),
        "failed checkpoint persistence must not allocate even an empty transaction namespace"
    );
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn import_recovery_sync_cancel_before_settle_ends_cancelled() {
    let root = TempDir::new().unwrap();
    let (manager, spool, job) = fixture(&root);
    let service =
        BulkBuildService::new(&manager, &spool, job, "cancelled-sync", Default::default());
    let publication = service.prepare_publication().unwrap();
    let staging = service.create_staging(&publication).unwrap();
    spool
        .transition_migration_phase(job, MigrationPhase::Staging)
        .unwrap();
    staging.manager().graceful_shutdown().await;
    drop(staging);
    let phase = spool.request_migration_cancel(job).unwrap();
    assert_eq!(phase.disposition, MigrationDisposition::Running);
    assert!(phase.cancel_requested);
    // There is no async metadata and no running supervisor; only durable crash residue.
    manager.graceful_shutdown().await;
    drop(manager);
    let reopened = IndexManager::new(root.path());
    let reports = reopened.repair_publications_before_serve().unwrap();
    MigrationJobRunner::new(reopened.clone(), None, 2)
        .recover_async_jobs_before_serve(&reports)
        .await
        .unwrap();
    assert_eq!(
        spool.read_migration_phase(job).unwrap().disposition,
        MigrationDisposition::Cancelled
    );
    assert!(spool.pending_import_batch(job).unwrap().is_none());
    assert!(!publication.paths().staging.parent().unwrap().exists());
    assert!(!root.path().join("cancelled-sync").exists());
    reopened.graceful_shutdown().await;
}

#[tokio::test]
async fn import_recovery_journaled_transaction_is_handed_to_publication_owner() {
    let root = TempDir::new().unwrap();
    let (manager, spool, job) = fixture(&root);
    let target = PublicationTarget::new("journaled-import").unwrap();
    let publication = PreStagedPublication::prepare(root.path(), target.clone()).unwrap();
    spool
        .record_pending_import_batch(
            job,
            &PendingImportCheckpoint {
                batch: PendingImportBatch {
                    batch_number: 1,
                    task_id: None,
                },
                target: target.clone(),
                transaction_id: publication.transaction_id().clone(),
            },
        )
        .unwrap();
    let paths = publication.paths().clone();
    let build_root = root.path().join("private-builder");
    let builder = IndexManager::new(&build_root);
    builder.create_tenant(target.as_str()).unwrap();
    builder
        .add_documents_durable(
            target.as_str(),
            vec![flapjack::types::Document::from_json(
                &serde_json::json!({"objectID":"kept", "title":"published"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    builder.graceful_shutdown().await;
    drop(builder);
    std::fs::rename(build_root.join(target.as_str()), &paths.staging).unwrap();
    // A real completed activation leaves its canonical committed journal. The
    // import checkpoint has not yet been cleared: recovery must hand off ownership.
    let journal = publication.activate_create_only().unwrap();
    assert_eq!(journal.phase, PublicationPhase::Committed);
    let bytes = std::fs::read(&paths.journal).unwrap();
    let target_meta = std::fs::read(root.path().join(target.as_str()).join("meta.json")).unwrap();
    let runner = MigrationJobRunner::new(manager.clone(), None, 2);
    assert!(!runner.recover_pending_import(&spool, job, &[]).unwrap());
    assert!(spool.pending_import_batch(job).unwrap().is_none());
    assert_eq!(std::fs::read(&paths.journal).unwrap(), bytes);
    assert_eq!(
        std::fs::read(root.path().join(target.as_str()).join("meta.json")).unwrap(),
        target_meta
    );
    assert_eq!(
        spool.read_migration_phase(job).unwrap().disposition,
        MigrationDisposition::Running
    );
    let reports = manager.repair_publications_before_serve().unwrap();
    let report = reports
        .iter()
        .find(|report| report.target == target)
        .unwrap();
    assert!(report_is_committed_loadable(report), "{report:?}");
    // The publication owner retains its last committed journal as evidence.
    assert!(paths.journal.exists());
    assert!(manager
        .get_document(target.as_str(), "kept")
        .unwrap()
        .is_some());
    manager.graceful_shutdown().await;
}
