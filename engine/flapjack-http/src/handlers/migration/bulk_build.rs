//! Shared owner for node-local staged bulk builds and atomic publication.

use super::document_write::{
    DocumentBatchWriter, DocumentWriteError, PendingImportBatch, PendingImportCheckpoint,
};
use super::source_identity_partitions::{SourceIdentityError, SourceIdentityValidation};
use super::spool::{MigrationPhase, SpoolError, SpoolStore};
use super::{migration_cancelled_error, spool_error, MigrateError, MigrationPublicationMode};
use crate::error_response::json_error_parts;
use crate::handlers::index_resource_store::{load_existing_store, IndexResourceStore};
use axum::http::StatusCode;
use flapjack::error::FlapjackError;
#[cfg(test)]
use flapjack::index::manager::publication::PublicationFaultPoint;
use flapjack::index::manager::publication::{
    abort_unjournaled_publication, fsync_dir, rename_with_transient_retry,
    PreStagedActivationError, PreStagedPublication, PublicationTarget, PublicationTransactionId,
};
use flapjack::index::rules::RuleStore;
use flapjack::index::synonyms::SynonymStore;
use flapjack::types::Document;
use flapjack::IndexManager;
use std::error::Error;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use uuid::Uuid;

// Backpressure can remain sticky across several 30-second observation samples while
// already-admitted writes drain and merge. Keep the migration-local retry budget
// high enough for the real staged writer to observe recovery instead of settling
// a transient pause as a terminal import failure.
pub(super) const DOCUMENT_WRITE_RETRY_CAP: Duration = Duration::from_secs(900);

#[cfg(test)]
pub(super) type BeforeDocumentBatchWriteHook =
    Arc<dyn Fn(&[Document]) -> Result<(), FlapjackError> + Send + Sync>;
#[cfg(test)]
pub(super) type AfterDocumentBatchWriteHook = Arc<dyn Fn(&flapjack::types::TaskInfo) + Send + Sync>;
#[cfg(test)]
type BulkBuildEventHook = Arc<dyn Fn(BulkBuildTestEvent) + Send + Sync>;
#[cfg(test)]
type BeforeDocumentAdmissionHook = Arc<dyn Fn(&Arc<IndexManager>, &str) + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct ObservationGate {
    pub(super) blocked: std::sync::atomic::AtomicBool,
    pub(super) entered: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct DocumentWaitTestHooks {
    pub(super) before_admission: BeforeDocumentAdmissionHook,
    pub(super) on_timeout: Arc<dyn Fn() + Send + Sync>,
    pub(super) observation_timeout: Duration,
    pub(super) settle_expiry: Option<Arc<tokio::sync::Notify>>,
    pub(super) observation_gate: Option<Arc<ObservationGate>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BulkBuildTestEvent {
    StagingWriterMergeQuiesced,
    PrepublicationValidationStarting,
    PrepublicationValidationVerdict,
    StagingReady,
    ActivationFence,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct BulkBuildTestHooks {
    pub(super) post_activation: Option<Arc<ObservationGate>>,
    document_wait: Option<DocumentWaitTestHooks>,
    event_hook: Option<BulkBuildEventHook>,
    replacement_publication_fault: Option<PublicationFaultPoint>,
    prepublication_validation_enabled: bool,
}

#[cfg(test)]
impl Default for BulkBuildTestHooks {
    fn default() -> Self {
        Self {
            post_activation: None,
            document_wait: None,
            event_hook: None,
            replacement_publication_fault: None,
            prepublication_validation_enabled: true,
        }
    }
}

#[cfg(test)]
impl BulkBuildTestHooks {
    pub(super) fn with_document_wait(mut self, hooks: DocumentWaitTestHooks) -> Self {
        self.document_wait = Some(hooks);
        self
    }
    pub(super) fn with_event_hook(
        mut self,
        hook: impl Fn(BulkBuildTestEvent) + Send + Sync + 'static,
    ) -> Self {
        self.event_hook = Some(Arc::new(hook));
        self
    }

    #[allow(dead_code)]
    pub(super) fn without_prepublication_validation(mut self) -> Self {
        self.prepublication_validation_enabled = false;
        self
    }

    pub(super) fn with_replacement_publication_fault(
        mut self,
        fault: PublicationFaultPoint,
    ) -> Self {
        self.replacement_publication_fault = Some(fault);
        self
    }

    fn emit(&self, event: BulkBuildTestEvent) {
        if let Some(hook) = &self.event_hook {
            hook(event);
        }
    }
}

/// Cancellation input shared by translation and the staged bulk-build owner.
#[derive(Clone)]
pub(super) struct MigrationCancellationCheck {
    spool: SpoolStore,
    job_uuid: Uuid,
}

impl MigrationCancellationCheck {
    pub(super) fn new(spool: &SpoolStore, job_uuid: Uuid) -> Self {
        Self {
            spool: spool.clone(),
            job_uuid,
        }
    }

    pub(super) fn spool(&self) -> &SpoolStore {
        &self.spool
    }
    pub(super) fn job_uuid(&self) -> Uuid {
        self.job_uuid
    }

    pub(super) fn cancel_requested(&self) -> Result<bool, SpoolError> {
        self.spool.cancel_requested(self.job_uuid)
    }

    pub(super) fn check(&self) -> Result<(), MigrateError> {
        match self.cancel_requested() {
            Ok(false) => Ok(()),
            Ok(true) => Err(migration_cancelled_error()),
            Err(error) => Err(spool_error(error)),
        }
    }
}

/// Counts verified from one staged or activated bulk-build generation.
#[derive(Debug, Clone, Copy)]
pub(super) struct BulkBuildCounts {
    pub(super) settings: bool,
    pub(super) documents: usize,
    pub(super) rules: usize,
    pub(super) synonyms: usize,
}

/// Staging index created and owned by [`BulkBuildService`].
pub(super) struct BulkBuildStaging {
    manager: Arc<IndexManager>,
    tenant: String,
    transaction_id: PublicationTransactionId,
}

impl BulkBuildStaging {
    pub(super) fn manager(&self) -> &Arc<IndexManager> {
        &self.manager
    }

    pub(super) fn tenant(&self) -> &str {
        &self.tenant
    }
}

/// Coordinates preparation, staging lifecycle, verification, and activation.
pub(super) struct BulkBuildService<'a> {
    state_manager: &'a Arc<IndexManager>,
    spool: &'a SpoolStore,
    job_uuid: Uuid,
    target_index: &'a str,
    cancellation: MigrationCancellationCheck,
    #[cfg(test)]
    test_hooks: BulkBuildTestHooks,
}

impl<'a> BulkBuildService<'a> {
    pub(super) fn new(
        state_manager: &'a Arc<IndexManager>,
        spool: &'a SpoolStore,
        job_uuid: Uuid,
        target_index: &'a str,
        #[cfg(test)] test_hooks: BulkBuildTestHooks,
    ) -> Self {
        Self {
            state_manager,
            spool,
            job_uuid,
            target_index,
            cancellation: MigrationCancellationCheck::new(spool, job_uuid),
            #[cfg(test)]
            test_hooks,
        }
    }

    pub(super) fn cancellation(&self) -> MigrationCancellationCheck {
        self.cancellation.clone()
    }

    pub(super) fn prepare_publication(&self) -> Result<PreStagedPublication, MigrateError> {
        let target =
            PublicationTarget::new(self.target_index.to_string()).map_err(flapjack_error)?;
        self.spool
            .transition_migration_phase(self.job_uuid, MigrationPhase::Preparing)
            .map_err(spool_error)?;
        // The checkpoint must exist before even the empty transaction namespace:
        // startup cannot infer ownership if the process stops between these writes.
        let publication = PreStagedPublication::prepare_with_intent(
            &self.state_manager.base_path,
            target,
            |target, transaction_id| {
                self.spool
                    .record_pending_import_batch(
                        self.job_uuid,
                        &PendingImportCheckpoint {
                            batch: PendingImportBatch {
                                batch_number: 1,
                                task_id: None,
                            },
                            target: target.clone(),
                            transaction_id: transaction_id.clone(),
                        },
                    )
                    .map_err(|error| flapjack::error::FlapjackError::Io(error.to_string()))
            },
        )
        .map_err(flapjack_error)?;
        self.spool
            .record_async_publication_receipt_if_present(
                self.job_uuid,
                publication.transaction_id().clone(),
                Some(publication.generation().clone()),
            )
            .map_err(spool_error)?;
        Ok(publication)
    }

    pub(super) fn create_staging(
        &self,
        publication: &PreStagedPublication,
    ) -> Result<BulkBuildStaging, MigrateError> {
        self.cancellation.check()?;
        let staging_parent = publication
            .paths()
            .staging
            .parent()
            .expect("publication staging path should have a transaction namespace");
        // Directory placement is temporary; durable tenant identity is not.
        // Keep the private manager inside this transaction so abort owns it,
        // without colliding with canonical staging/backup/journal names.
        let tenant = self.target_index.to_string();
        let manager = IndexManager::new_for_bulk_build(
            staging_parent.join(".bulk-build"),
            flapjack::index::BulkBuildWriterConfig::from_env(),
        );
        self.cancellation.check()?;
        manager.create_tenant(&tenant).map_err(flapjack_error)?;
        Ok(BulkBuildStaging {
            manager,
            tenant,
            transaction_id: publication.transaction_id().clone(),
        })
    }

    pub(super) fn spawn_document_writer(
        &self,
        staging: &BulkBuildStaging,
        #[cfg(test)] before_write: Option<BeforeDocumentBatchWriteHook>,
        #[cfg(test)] after_write: Option<AfterDocumentBatchWriteHook>,
        #[cfg(test)] retry_cap: Option<Duration>,
    ) -> (
        SyncSender<Vec<Document>>,
        JoinHandle<Result<(), DocumentWriteError>>,
    ) {
        let (document_sender, document_receiver) =
            std::sync::mpsc::sync_channel::<Vec<Document>>(1);
        let staging_manager = Arc::clone(&staging.manager);
        let staging_tenant = staging.tenant.clone();
        let publication_transaction_id = staging.transaction_id.clone();
        let publication_base = self.state_manager.base_path.clone();
        let cancellation = self.cancellation.clone();
        #[cfg(test)]
        let retry_cap = retry_cap.unwrap_or(DOCUMENT_WRITE_RETRY_CAP);
        #[cfg(test)]
        let document_wait = self.test_hooks.document_wait.clone();
        #[cfg(not(test))]
        let retry_cap = DOCUMENT_WRITE_RETRY_CAP;
        let writer = std::thread::spawn(move || -> Result<(), DocumentWriteError> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(FlapjackError::from)?;
            let batch_writer = DocumentBatchWriter {
                staging_manager,
                staging_tenant,
                publication_transaction_id,
                cancellation,
                retry_cap,
                last_admission: Default::default(),
                #[cfg(test)]
                before_write,
                #[cfg(test)]
                document_wait,
            };
            let mut batch_number = 0;
            while let Ok(batch) = document_receiver.recv() {
                batch_number += 1;
                let result = match batch_writer.write(&runtime, &batch, batch_number) {
                    Ok(task) => task,
                    Err(error) => {
                        // Keep the completion runtime alive while the OS writer
                        // exits, then retry the canonical private-folder abort.
                        std::thread::spawn(move || {
                            let _ = runtime
                                .block_on(batch_writer.staging_manager.drain_all_write_queues());
                            let target = PublicationTarget::new(batch_writer.staging_tenant)
                                .expect("already validated import target");
                            if let Err(error) = abort_unjournaled_publication(
                                &publication_base,
                                target,
                                &batch_writer.publication_transaction_id,
                            ) {
                                tracing::warn!(%error, "aborted import cleanup failed");
                            }
                        });
                        return Err(error);
                    }
                };
                let Some(task) = result else {
                    continue;
                };
                #[cfg(test)]
                if let Some(hook) = &after_write {
                    let committed_task = batch_writer.staging_manager.get_task(&task.id)?;
                    hook(&committed_task);
                }
                #[cfg(not(test))]
                let _ = task;
            }
            // The OS worker owns its runtime; this runtime owns its completion
            // monitor. Drive it through worker/merge completion before release.
            // finish_staging retains its separate publication-quiescence check.
            runtime.block_on(batch_writer.staging_manager.drain_all_write_queues())?;
            Ok(())
        });
        (document_sender, writer)
    }

    pub(super) fn join_document_writer(
        &self,
        document_writer: JoinHandle<Result<(), DocumentWriteError>>,
    ) -> Result<(), MigrateError> {
        document_writer
            .join()
            .map_err(|_| {
                flapjack_error(FlapjackError::Io(
                    "migration staging document writer panicked".to_string(),
                ))
            })?
            .map_err(DocumentWriteError::into_migrate_error)
    }

    pub(super) async fn finish_staging(
        &self,
        staging: BulkBuildStaging,
        publication: &PreStagedPublication,
        source_identity_validation: SourceIdentityValidation,
    ) -> Result<BulkBuildCounts, MigrateError> {
        staging
            .manager
            .drain_all_write_queues()
            .await
            .map_err(flapjack_error)?;
        staging
            .manager
            .unload(&staging.tenant)
            .map_err(flapjack_error)?;
        #[cfg(test)]
        self.test_hooks
            .emit(BulkBuildTestEvent::StagingWriterMergeQuiesced);
        staging
            .manager
            .scrub_transient_runtime_artifacts(&staging.tenant)
            .map_err(flapjack_error)?;
        self.cancellation.check()?;
        let counts = self.counts_for(&staging.manager, &staging.tenant)?;
        self.validate_before_publication(source_identity_validation)?;
        // counts_for reopens the index. Close that handle and drop the private
        // manager before moving its tree; no writer may recreate the old path.
        staging
            .manager
            .unload(&staging.tenant)
            .map_err(flapjack_error)?;
        let build_root = staging.manager.base_path.clone();
        let tenant_path = build_root.join(&staging.tenant);
        drop(staging);
        rename_with_transient_retry(&tenant_path, &publication.paths().staging)
            .map_err(|error| flapjack_error(error.into()))?;
        fsync_dir(&build_root).map_err(|error| flapjack_error(error.into()))?;
        // Only the retired private manager's runtime residue remains here.
        std::fs::remove_dir_all(&build_root).map_err(|error| flapjack_error(error.into()))?;
        fsync_dir(
            publication
                .paths()
                .staging
                .parent()
                .expect("transaction namespace"),
        )
        .map_err(|error| flapjack_error(error.into()))?;
        #[cfg(test)]
        self.test_hooks.emit(BulkBuildTestEvent::StagingReady);
        Ok(counts)
    }

    pub(super) async fn activate(
        &self,
        publication: PreStagedPublication,
        publication_mode: MigrationPublicationMode,
    ) -> Result<(), MigrateError> {
        #[cfg(test)]
        self.test_hooks.emit(BulkBuildTestEvent::ActivationFence);
        match publication_mode {
            MigrationPublicationMode::CreateOnly => {
                publication
                    .activate_create_only()
                    .map_err(activation_error)?;
            }
            MigrationPublicationMode::ReplaceExisting { staging_baseline } => {
                #[cfg(test)]
                let activation = match self.test_hooks.replacement_publication_fault {
                    Some(fault) => {
                        self.state_manager
                            .replace_index_contents_from_pre_staged_with_publication_fault_for_test_support(
                                publication,
                                self.target_index,
                                staging_baseline,
                                fault,
                            )
                            .await
                    }
                    None => {
                        self.state_manager
                            .replace_index_contents_from_pre_staged(
                                publication,
                                self.target_index,
                                staging_baseline,
                            )
                            .await
                    }
                };
                #[cfg(not(test))]
                let activation = self
                    .state_manager
                    .replace_index_contents_from_pre_staged(
                        publication,
                        self.target_index,
                        staging_baseline,
                    )
                    .await;
                activation.map_err(flapjack_error)?;
            }
        }
        // Activation has journaled the transaction. A leftover checkpoint is
        // safe: recovery recognizes that journal instead of aborting publication.
        if let Err(error) = self.spool.clear_pending_import_batch(self.job_uuid) {
            tracing::warn!(%error, "published import checkpoint cleanup deferred to recovery");
        }
        Ok(())
    }

    pub(super) fn activated_counts(&self) -> Result<BulkBuildCounts, MigrateError> {
        self.counts_for(self.state_manager, self.target_index)
    }

    fn counts_for(
        &self,
        manager: &Arc<IndexManager>,
        tenant: &str,
    ) -> Result<BulkBuildCounts, MigrateError> {
        let index = manager.get_or_load(tenant).map_err(flapjack_error)?;
        let documents = index.reader().searcher().num_docs() as usize;
        let rules = resource_count::<RuleStore>(manager, tenant)?;
        let synonyms = resource_count::<SynonymStore>(manager, tenant)?;
        let settings = manager.get_settings(tenant).is_some();
        if !settings {
            return Err(internal_error());
        }
        tracing::debug!(
            target_index = self.target_index,
            documents,
            rules,
            synonyms,
            "validated bulk-build generation counts"
        );
        Ok(BulkBuildCounts {
            settings,
            documents,
            rules,
            synonyms,
        })
    }

    fn validate_before_publication(
        &self,
        validation: SourceIdentityValidation,
    ) -> Result<(), MigrateError> {
        #[cfg(test)]
        self.test_hooks
            .emit(BulkBuildTestEvent::PrepublicationValidationStarting);
        #[cfg(test)]
        let result = if self.test_hooks.prepublication_validation_enabled {
            validation.into_result()
        } else {
            Ok(())
        };
        #[cfg(not(test))]
        let result = validation.into_result();
        #[cfg(test)]
        self.test_hooks
            .emit(BulkBuildTestEvent::PrepublicationValidationVerdict);
        result.map_err(source_identity_validation_error)
    }
}

fn resource_count<S>(manager: &Arc<IndexManager>, tenant: &str) -> Result<usize, MigrateError>
where
    S: IndexResourceStore,
{
    Ok(load_existing_store::<S>(manager, tenant)
        .map_err(flapjack_error)?
        .map(|store| store.count())
        .unwrap_or(0))
}

fn activation_error(error: PreStagedActivationError) -> MigrateError {
    let mut source = error.source();
    while let Some(error_source) = source {
        if let Some(error) = error_source.downcast_ref::<FlapjackError>() {
            if matches!(error, FlapjackError::IndexAlreadyExists(_)) {
                return flapjack_error(error.clone());
            }
        }
        source = error_source.source();
    }
    internal_error()
}

pub(super) fn flapjack_error(error: FlapjackError) -> MigrateError {
    if let Some(code) = error.replacement_refusal_code() {
        return (
            error.status_code(),
            axum::Json(serde_json::json!({
                "message": error.api_message(), "status": error.status_code().as_u16(),
                "code": code
            })),
        );
    }
    json_error_parts(error.status_code(), error.api_message())
}

fn internal_error() -> MigrateError {
    json_error_parts(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn source_identity_validation_error(error: SourceIdentityError) -> MigrateError {
    match error {
        SourceIdentityError::Duplicate { first, second } => json_error_parts(
            StatusCode::BAD_REQUEST,
            format!(
                "duplicate source objectID first appeared at page {}, item {} and again at page {}, item {}",
                first.0, first.1, second.0, second.1
            ),
        ),
        _ => internal_error(),
    }
}

#[cfg(test)]
#[path = "geo_admission_private_tests.rs"]
mod geo_admission_private_tests;
