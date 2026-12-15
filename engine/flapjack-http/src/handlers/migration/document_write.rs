//! An admitted insert-only import batch is observed, never blindly resent.
use super::bulk_build::{flapjack_error, MigrationCancellationCheck};
#[cfg(test)]
use super::bulk_build::{BeforeDocumentBatchWriteHook, DocumentWaitTestHooks};
use super::spool::{MigrationImportWarning, SpoolStore};
use super::MigrateError;
use axum::{http::StatusCode, Json};
use flapjack::index::manager::publication::{PublicationTarget, PublicationTransactionId};
use flapjack::{
    error::FlapjackError,
    types::{Document, TaskInfo, TaskStatus},
    IndexManager,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

// Includes the original acknowledgment wait. Dec 11 local first look: Apple M5
// Max, 128 GiB host; Linux arm64 Docker limited to 2 CPUs / 2 GiB, released
// engine 1.0.36 (fab7c36d041e137114d58535d8a7695b05ae8773). At 500,000
// records, the incremental 250,000-record seed (25 x 10,000-record HTTP batches)
// completed in 29.349956s. That ENTIRE seed is a conservative observed upper
// bound for any one of its batch commits; 3x = 88.049868s < 120s. Separately,
// a 100,000-record native M5 Max run measured a 1.775s maximum durable batch ack.
// This is a local measurement, not a guarantee for 1M records or production.
pub(super) const DOCUMENT_WRITE_SETTLE_CAP: Duration = Duration::from_secs(120);
pub(super) const IMPORT_STALLED: &str = "import_stalled_outcome_unknown";
const IMPORT_FAILED: &str = "import_batch_failed";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PendingImportBatch {
    pub(super) batch_number: usize,
    #[serde(rename = "taskID")]
    pub(super) task_id: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PendingImportCheckpoint {
    pub(super) batch: PendingImportBatch,
    pub(super) target: PublicationTarget,
    pub(super) transaction_id: PublicationTransactionId,
}

impl PendingImportBatch {
    pub(super) fn diagnostic(self, code: &str) -> MigrationImportWarning {
        MigrationImportWarning {
            code: code.into(),
            message: self.message(code),
            resource: "Document".into(),
            page_index: None,
            item_index: None,
            json_path: "$".into(),
        }
    }

    fn message(self, code: &str) -> String {
        let task = self
            .task_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "not recorded".into());
        if code == IMPORT_STALLED {
            format!("Import stalled, outcome unknown at batch {}, task {task}. Start a new import from zero.", self.batch_number)
        } else {
            format!("Import batch {}, task {task} failed. Staged data was not published; start a new import from zero.", self.batch_number)
        }
    }
}

pub(super) enum DocumentWriteError {
    Other(FlapjackError),
    Cancelled,
    Failed(PendingImportBatch, StatusCode),
    Stalled(PendingImportBatch),
}

impl From<FlapjackError> for DocumentWriteError {
    fn from(error: FlapjackError) -> Self {
        Self::Other(error)
    }
}

impl DocumentWriteError {
    pub(super) fn into_migrate_error(self) -> MigrateError {
        let (pending, code, status) = match self {
            Self::Other(error) => return flapjack_error(error),
            Self::Cancelled => return super::migration_cancelled_error(),
            Self::Failed(pending, status) => (pending, IMPORT_FAILED, status),
            Self::Stalled(pending) => (pending, IMPORT_STALLED, StatusCode::SERVICE_UNAVAILABLE),
        };
        (
            status,
            Json(
                json!({"code":code,"state":code,"batchNumber":pending.batch_number,
            "taskID":pending.task_id,"message":pending.message(code),"status":status.as_u16()}),
            ),
        )
    }
}

pub(super) fn failure_diagnostic(error: &MigrateError) -> Option<MigrationImportWarning> {
    let body = &error.1 .0;
    let code = body.get("code")?.as_str()?;
    if !matches!(code, IMPORT_STALLED | IMPORT_FAILED) {
        return None;
    }
    let batch_number = usize::try_from(body.get("batchNumber")?.as_u64()?).ok()?;
    if batch_number == 0 {
        return None;
    }
    let task_id = match body.get("taskID")? {
        serde_json::Value::Null => None,
        value => Some(value.as_i64().filter(|id| *id > 0)?),
    };
    Some(
        PendingImportBatch {
            batch_number,
            task_id,
        }
        .diagnostic(code),
    )
}

// The ordered producer owns one writer for one private publication transaction.
// Keep only its current/last admission. Earlier batch numbers are refused; a
// process restart still aborts staging instead of resuming this in-memory state.
pub(super) struct BatchAdmission {
    number: usize,
    digest: [u8; 32],
    task: Option<TaskInfo>,
}

#[cfg(test)]
thread_local! {
    // Same-thread probe for the real writer and a bounded local benchmark only.
    static DIGEST_PROBE: std::cell::Cell<(usize, bool)> = const { std::cell::Cell::new((0, false)) };
}

fn batch_digest(batch: &[Document]) -> Result<[u8; 32], FlapjackError> {
    #[cfg(test)]
    if DIGEST_PROBE.with(|probe| {
        let (count, skip) = probe.get();
        probe.set((count + 1, skip));
        skip
    }) {
        return Ok([0; 32]);
    }
    let mut digest = Sha256::new();
    for document in batch {
        let mut value = document.to_json();
        value.sort_all_objects();
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| FlapjackError::InvalidDocument(error.to_string()))?;
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    Ok(digest.finalize().into())
}

pub(super) struct DocumentBatchWriter {
    pub(super) staging_manager: Arc<IndexManager>,
    pub(super) staging_tenant: String,
    pub(super) publication_transaction_id: PublicationTransactionId,
    pub(super) cancellation: MigrationCancellationCheck,
    pub(super) retry_cap: Duration,
    pub(super) last_admission: Mutex<Option<BatchAdmission>>,
    #[cfg(test)]
    pub(super) before_write: Option<BeforeDocumentBatchWriteHook>,
    #[cfg(test)]
    pub(super) document_wait: Option<DocumentWaitTestHooks>,
}

impl DocumentBatchWriter {
    pub(super) fn write(
        &self,
        runtime: &tokio::runtime::Runtime,
        batch: &[Document],
        batch_number: usize,
    ) -> Result<Option<TaskInfo>, DocumentWriteError> {
        runtime.block_on(self.write_and_settle(batch, batch_number))
    }

    fn spool(&self) -> &SpoolStore {
        self.cancellation.spool()
    }

    fn persist(&self, pending: &PendingImportBatch) -> Result<(), DocumentWriteError> {
        self.spool()
            .record_pending_import_batch(
                self.cancellation.job_uuid(),
                &PendingImportCheckpoint {
                    batch: *pending,
                    target: PublicationTarget::new(self.staging_tenant.clone())?,
                    transaction_id: self.publication_transaction_id.clone(),
                },
            )
            .map_err(|error| FlapjackError::Io(error.to_string()).into())
    }

    async fn write_and_settle(
        &self,
        batch: &[Document],
        batch_number: usize,
    ) -> Result<Option<TaskInfo>, DocumentWriteError> {
        // New admission only; replay and already-admitted application bypass it.
        for document in batch {
            crate::handlers::objects::validate_geoloc_admission(
                || document.id.clone(),
                document.fields.get("_geoloc"),
            )?;
        }
        let mut pending = PendingImportBatch {
            batch_number,
            task_id: None,
        };
        // An intent before admission closes the crash gap. No task ID is invented
        // if the process stops before its admitted ID can be recorded.
        self.persist(&pending)?;
        let task = self.admit(batch, pending).await?;
        let Some(task) = task else {
            return Ok(None);
        };
        let deadline = tokio::time::Instant::now() + DOCUMENT_WRITE_SETTLE_CAP;
        pending.task_id = Some(task.numeric_id);
        if self.persist(&pending).is_err() {
            return Err(DocumentWriteError::Stalled(pending));
        }
        let result = tokio::select! {
            biased;
            cancellation = self.cancelled() => return Err(cancellation),
            result = self.observe_with_deadline(&task, deadline) => result,
        };
        match result {
            Ok(Ok(())) => {
                self.persist(&PendingImportBatch {
                    batch_number: batch_number.saturating_add(1),
                    task_id: None,
                })
                .map_err(|_| DocumentWriteError::Stalled(pending))?;
                Ok(Some(task))
            }
            Ok(Err(status)) => Err(DocumentWriteError::Failed(pending, status)),
            Err(_) => Err(DocumentWriteError::Stalled(pending)),
        }
    }

    fn admit_once(
        &self,
        batch: &[Document],
        number: usize,
        digest: [u8; 32],
    ) -> Result<Option<TaskInfo>, FlapjackError> {
        let mut last = self.last_admission.lock().map_err(|_| {
            FlapjackError::Io("import batch admission identity lock poisoned".into())
        })?;
        if let Some(previous) = last.as_ref() {
            if number < previous.number {
                return Err(FlapjackError::InvalidDocument(
                    "import batch identity is older than the last admitted batch".into(),
                ));
            }
            if number == previous.number {
                if digest != previous.digest {
                    return Err(FlapjackError::InvalidDocument(
                        "import batch identity reused with different records".into(),
                    ));
                }
                return previous
                    .task
                    .clone()
                    .map(Some)
                    .ok_or(FlapjackError::WriteAckTimeout);
            }
        }
        // Only admission or an uncertain admission consumes the identity. A
        // definite refusal can retry normally, and never becomes an extra task.
        let result = self.admit_new_once(batch);
        let task = match &result {
            Ok(Some(task)) => Some(task.clone()),
            Err(error) if error.write_outcome_is_unknown() => None,
            _ => return result,
        };
        *last = Some(BatchAdmission {
            number,
            digest,
            task,
        });
        result
    }

    fn admit_new_once(&self, batch: &[Document]) -> Result<Option<TaskInfo>, FlapjackError> {
        #[cfg(test)]
        if let Some(hook) = &self.before_write {
            hook(batch)?;
        }
        if self
            .cancellation
            .cancel_requested()
            .map_err(|e| FlapjackError::Io(e.to_string()))?
        {
            return Ok(None);
        }
        #[cfg(test)]
        if let Some(hooks) = &self.document_wait {
            (hooks.before_admission)(&self.staging_manager, &self.staging_tenant);
        }
        self.staging_manager
            .admit_documents_insert_durable(&self.staging_tenant, batch.to_vec())
            .map(Some)
    }

    async fn admit(
        &self,
        batch: &[Document],
        pending: PendingImportBatch,
    ) -> Result<Option<TaskInfo>, DocumentWriteError> {
        let start = tokio::time::Instant::now();
        // One immutable identity for this batch, including definite refusals.
        let digest = batch_digest(batch)?;
        let mut attempts = 0;
        loop {
            match self.admit_once(batch, pending.batch_number, digest) {
                Ok(task) => return Ok(task),
                Err(error) => {
                    if error.write_outcome_is_unknown() {
                        return Err(DocumentWriteError::Stalled(pending));
                    }
                    let Some(delay) = error.retry_after() else {
                        return Err(error.into());
                    };
                    if start.elapsed().saturating_add(delay) > self.retry_cap {
                        return Err(error.into());
                    }
                    attempts += 1;
                    tracing::warn!(attempt=attempts, elapsed=?start.elapsed(), retry_cap=?self.retry_cap,
                        staging_tenant=%self.staging_tenant, error=%error, "flapjack.migration.bulk_build.backpressure_retry");
                    // Keep driving the staging runtime while admitted work drains.
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn cancelled(&self) -> DocumentWriteError {
        loop {
            match self.cancellation.cancel_requested() {
                Ok(true) => return DocumentWriteError::Cancelled,
                Err(error) => return FlapjackError::Io(error.to_string()).into(),
                Ok(false) => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
    }

    async fn observe_with_deadline(
        &self,
        task: &TaskInfo,
        deadline: tokio::time::Instant,
    ) -> Result<Result<(), StatusCode>, ()> {
        #[cfg(test)]
        if let Some(expiry) = self
            .document_wait
            .as_ref()
            .and_then(|hooks| hooks.settle_expiry.as_ref())
        {
            return tokio::select! {
                result = self.observe(task) => Ok(result),
                () = expiry.notified() => Err(()),
            };
        }
        tokio::time::timeout_at(deadline, self.observe(task))
            .await
            .map_err(|_| ())
    }

    async fn observe(&self, task: &TaskInfo) -> Result<(), StatusCode> {
        loop {
            #[cfg(test)]
            if let Some(gate) = self
                .document_wait
                .as_ref()
                .and_then(|hooks| hooks.observation_gate.as_ref())
            {
                if gate.blocked.load(std::sync::atomic::Ordering::SeqCst) {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            let wait = self.staging_manager.wait_for_write_durable(&task.id);
            #[cfg(test)]
            let result = if let Some(hooks) = &self.document_wait {
                IndexManager::with_durable_write_timeout_for_test(hooks.observation_timeout, wait)
                    .await
            } else {
                wait.await
            };
            #[cfg(not(test))]
            let result = wait.await;
            #[cfg(test)]
            if result
                .as_ref()
                .is_err_and(|error| error.write_outcome_is_unknown())
            {
                if let Some(hooks) = &self.document_wait {
                    (hooks.on_timeout)();
                }
            }
            if let Ok(current) = self.staging_manager.get_task(&task.id) {
                match current.status {
                    // Native TaskInfo carries a mandatory rejection count. A
                    // missing task stays uncertain below; never assume zero.
                    TaskStatus::Succeeded
                        if current.rejected_count != 0
                            || !current.rejected_documents.is_empty() =>
                    {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    TaskStatus::Succeeded => {
                        // A timeout is an observation, not a terminal failure.
                        // Confirm again if completion raced the expired waiter.
                        if !result
                            .as_ref()
                            .is_err_and(|error| error.write_outcome_is_unknown())
                        {
                            return result.map_err(|error| error.status_code());
                        }
                    }
                    TaskStatus::Failed(_) => {
                        return Err(result
                            .err()
                            .map(|e| e.status_code())
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
                    }
                    TaskStatus::Enqueued | TaskStatus::Processing => {}
                }
            }
            // Even an admission-only success is not a published batch. Observe
            // that SAME task again; no path here can enqueue a second insert.
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

#[cfg(test)]
#[path = "import_retry_tests.rs"]
mod import_retry_tests;
