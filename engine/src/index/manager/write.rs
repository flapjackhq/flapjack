//! Stub summary for engine/src/index/manager/write.rs.
use super::*;
#[cfg(test)]
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
// The idle-progress deadline is measured on the same monotonic clock that
// `tokio::time::sleep` (below) drives the poll loop with, so a paused test clock
// controls the deadline and the sleeps together instead of racing wall time.
use tokio::time::Instant;

/// Default durable HTTP-write deadline, overridable through
/// `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS`. It bounds dead-consumer waits without
/// affecting ordinary commits (PL-13 silent-drop failure mode).
const DEFAULT_WRITE_DURABLE_TIMEOUT_MS: u64 = 30_000;
const WRITE_DURABLE_FAIL_CLOSED_GRACE_MS: u64 = 1_000;
const WRITE_DURABLE_POLL_INTERVAL: Duration = Duration::from_millis(10);
// WriteNotApplied and WriteAckTimeout deliberately share their public display.
// Keep a distinct terminal marker so a later waiter cannot confuse proof of
// successful compensation with an uncertain timeout.
const COMPENSATED_WRITE_TASK_FAILURE: &str =
    "Write not applied: stopped-worker recovery removed all replay routes";

#[cfg(any(test, feature = "fault-injection"))]
tokio::task_local! {
    static WRITE_DURABLE_TIMEOUT_FOR_TEST: Duration;
}

/// Runtime HA application retains this completion owner across HTTP cancellation.
#[cfg(feature = "s3-snapshots")]
pub(crate) struct HaReplayTask {
    id: String,
    source_seq: u64,
}

#[derive(Clone, Copy)]
enum WriteAdmissionMode {
    Live,
    Durable,
    #[cfg(feature = "s3-snapshots")]
    HaReplay,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DurableWriteProgress {
    status: TaskStatus,
    received_documents: usize,
    indexed_documents: usize,
}

impl DurableWriteProgress {
    fn from_task(task: &TaskInfo) -> Self {
        Self {
            status: task.status.clone(),
            received_documents: task.received_documents,
            indexed_documents: task.indexed_documents,
        }
    }

    fn advanced_beyond(&self, previous: &Self) -> bool {
        self.status != previous.status
            || self.received_documents > previous.received_documents
            || self.indexed_documents > previous.indexed_documents
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteAdmissionCheckpoint {
    Captured,
    Validated,
}

#[cfg(test)]
type WriteAdmissionCheckpointHook =
    Arc<dyn Fn(&str, WriteAdmissionCheckpoint) + Send + Sync + 'static>;

#[cfg(test)]
type LoadWriteQueueCheckpointHook = Arc<dyn Fn(&str) + Send + Sync + 'static>;

#[cfg(test)]
static WRITE_ADMISSION_CHECKPOINT_HOOK: OnceLock<Mutex<Option<WriteAdmissionCheckpointHook>>> =
    OnceLock::new();

#[cfg(test)]
static LOAD_WRITE_QUEUE_CHECKPOINT_HOOK: OnceLock<Mutex<Option<LoadWriteQueueCheckpointHook>>> =
    OnceLock::new();

#[cfg(test)]
pub(crate) struct WriteAdmissionCheckpointHookGuard {
    previous: Option<WriteAdmissionCheckpointHook>,
}

#[cfg(test)]
pub(crate) struct LoadWriteQueueCheckpointHookGuard {
    previous: Option<LoadWriteQueueCheckpointHook>,
}

#[cfg(test)]
impl Drop for WriteAdmissionCheckpointHookGuard {
    fn drop(&mut self) {
        *write_admission_checkpoint_hook().lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
impl Drop for LoadWriteQueueCheckpointHookGuard {
    fn drop(&mut self) {
        *load_write_queue_checkpoint_hook().lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
fn write_admission_checkpoint_hook() -> &'static Mutex<Option<WriteAdmissionCheckpointHook>> {
    WRITE_ADMISSION_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn load_write_queue_checkpoint_hook() -> &'static Mutex<Option<LoadWriteQueueCheckpointHook>> {
    LOAD_WRITE_QUEUE_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

/// A tenant's write-queue sender and the one `Index` its worker commits
/// through. Each commit reloads only this index's reader, so reads are served
/// from this same index: a second open copy would never see later commits.
#[derive(Clone)]
pub(crate) struct TenantWriteQueue {
    pub(crate) sender: WriteQueue,
    pub(crate) index: Arc<Index>,
}

struct ReservedWrite<'a> {
    permit: tokio::sync::mpsc::Permit<'a, WriteOp>,
    epoch: publication::PublicationEpoch,
    generation: Option<uuid::Uuid>,
}

impl super::IndexManager {
    #[cfg(test)]
    pub(crate) fn set_write_admission_checkpoint_hook_for_test(
        hook: impl Fn(&str, WriteAdmissionCheckpoint) + Send + Sync + 'static,
    ) -> WriteAdmissionCheckpointHookGuard {
        let mut slot = write_admission_checkpoint_hook().lock().unwrap();
        WriteAdmissionCheckpointHookGuard {
            previous: slot.replace(Arc::new(hook)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_load_write_queue_checkpoint_hook_for_test(
        hook: impl Fn(&str) + Send + Sync + 'static,
    ) -> LoadWriteQueueCheckpointHookGuard {
        let mut slot = load_write_queue_checkpoint_hook().lock().unwrap();
        LoadWriteQueueCheckpointHookGuard {
            previous: slot.replace(Arc::new(hook)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_write_admission_after_stage_hook_for_test(
        &self,
        tenant_id: &str,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> Result<()> {
        self.get_or_create_admission_store(tenant_id)?
            .set_after_stage_hook(hook);
        Ok(())
    }

    #[cfg(test)]
    fn run_write_admission_checkpoint_for_test(
        tenant_id: &str,
        checkpoint: WriteAdmissionCheckpoint,
    ) {
        let hook = write_admission_checkpoint_hook().lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(tenant_id, checkpoint);
        }
    }

    #[cfg(test)]
    fn run_load_write_queue_checkpoint_for_test(tenant_id: &str) {
        let hook = load_write_queue_checkpoint_hook().lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(tenant_id);
        }
    }

    fn get_or_create_admission_store(&self, tenant_id: &str) -> Result<Arc<WriteAdmissionStore>> {
        if let Some(store) = self.admission_stores.get(tenant_id) {
            return Ok(Arc::clone(store.value()));
        }

        let store = Arc::new(WriteAdmissionStore::open(&self.base_path, tenant_id)?);
        Ok(Arc::clone(
            self.admission_stores
                .entry(tenant_id.to_string())
                .or_insert(store)
                .value(),
        ))
    }

    /// Parse a canonical task key (`task_<tenant>_<suffix>`) and return the tenant id.
    ///
    /// Numeric aliases and malformed IDs return `None`.
    pub(crate) fn tenant_id_from_task_key(task_id: &str) -> Option<&str> {
        task_id.strip_prefix("task_")?;
        TaskInfo::index_name_from_id(task_id)
    }

    fn error_from_terminal_task_failure(message: &str) -> FlapjackError {
        if message == COMPENSATED_WRITE_TASK_FAILURE {
            return FlapjackError::WriteNotApplied;
        }
        if let Some((current, max)) = parse_writer_contention_failure(message) {
            return FlapjackError::TooManyConcurrentWrites { current, max };
        }
        if let Some(detail) = message.strip_prefix("Application configuration unavailable: ") {
            return FlapjackError::ApplicationConfigurationUnavailable(detail.to_string());
        }
        if message == FlapjackError::HaOperationRefused.to_string() {
            return FlapjackError::HaOperationRefused;
        }
        FlapjackError::Tantivy(message.to_string())
    }

    fn validate_completed_write(task: &TaskInfo) -> Result<()> {
        if task.rejected_count > 0 || !task.rejected_documents.is_empty() {
            let message = task
                .rejected_documents
                .first()
                .map(|failure| failure.message.clone())
                .unwrap_or_else(|| {
                    "One or more documents were rejected during indexing".to_string()
                });
            return Err(FlapjackError::InvalidDocument(message));
        }
        Ok(())
    }

    /// Publish runtime state for a loaded tenant unless publication is fenced.
    ///
    /// Loading is not a write, so a fenced search still receives its opened index.
    /// The reservation covers eager writer creation and cache publication as one
    /// operation: a later fence waits for both, while a load that observes an
    /// existing fence returns without leaving pre-publication runtime state behind.
    /// The write side needs no such check because admission already holds the
    /// publication epoch admission guard.
    pub(super) fn publish_loaded_runtime_state_if_unfenced(
        &self,
        tenant_id: &str,
        index: Arc<Index>,
        participation: Option<&publication::PublicationUnfencedOperation>,
    ) -> Result<Arc<Index>> {
        if participation.is_none() {
            return Ok(index);
        }
        #[cfg(test)]
        Self::run_load_write_queue_checkpoint_for_test(tenant_id);
        let queue = self.get_or_create_write_queue(tenant_id, &index)?;
        #[cfg(feature = "vector-search")]
        self.load_vector_index(tenant_id, &self.base_path.join(tenant_id));
        // A live queue that already exists keeps the index it commits through.
        // Serve reads from that index and drop this caller's copy, whose reader
        // no commit reloads. An exited worker refuses writes; serve this copy.
        let index = if queue.sender.is_closed() {
            index
        } else {
            queue.index
        };
        Ok(self.cache_loaded_index(tenant_id, index))
    }

    /// The tenant's write queue while its worker runs. A worker that exited
    /// (a failed commit) stays registered so writes are refused until restart
    /// recovery, but its index is never adopted: loads open a fresh copy.
    pub(super) fn live_write_queue(&self, tenant_id: &str) -> Option<TenantWriteQueue> {
        self.write_queues
            .get(tenant_id)
            .filter(|queue| !queue.sender.is_closed())
            .map(|queue| queue.clone())
    }

    /// Under the load lock, before a cold load opens anything: a live write
    /// queue already holds the index every commit reloads, so serve that one
    /// (cached unless the load is fenced) instead of a copy to discard.
    pub(super) fn adopt_live_write_queue_index(
        &self,
        tenant_id: &str,
        participation: Option<&publication::PublicationUnfencedOperation>,
    ) -> Option<Arc<Index>> {
        let index = self.live_write_queue(tenant_id)?.index;
        Some(match participation {
            Some(_) => self.cache_loaded_index(tenant_id, index),
            None => index,
        })
    }

    /// Get or create a write queue for the given tenant.
    ///
    /// DRY helper — all write paths (add, delete, compact) go through this.
    /// Handles oplog creation, write queue spawning, and vector context setup.
    pub(super) fn get_or_create_write_queue(
        &self,
        tenant_id: &str,
        index: &Arc<Index>,
    ) -> Result<TenantWriteQueue> {
        if let Some(queue) = self.write_queues.get(tenant_id) {
            return Ok(queue.clone());
        }

        let oplog = self.get_or_create_oplog_result(tenant_id)?;
        let admission_store = self.get_or_create_admission_store(tenant_id)?;
        let entry = self
            .write_queues
            .entry(tenant_id.to_string())
            .or_try_insert_with(|| -> Result<TenantWriteQueue> {
                #[cfg(feature = "vector-search")]
                let vector_ctx = VectorWriteContext::new(Arc::clone(&self.vector_indices));
                #[cfg(not(feature = "vector-search"))]
                let vector_ctx = VectorWriteContext::new();
                let (queue, handle, cancellation, worker_completion) =
                    create_write_queue(WriteQueueContext {
                        manager: self.self_weak.clone(),
                        tenant_id: tenant_id.to_string(),
                        index: Arc::clone(index),
                        tasks: Arc::clone(&self.tasks),
                        task_retention: Arc::clone(&self.task_retention),
                        base_path: self.base_path.clone(),
                        oplog: Some(Arc::clone(&oplog)),
                        admission_store: Arc::clone(&admission_store),
                        facet_cache: Arc::clone(&self.facet_cache),
                        vector_ctx,
                        queue_metrics_id: 0,
                        writer_buffer_size: self.write_queue_writer_buffer_size(),
                        #[cfg(test)]
                        test_overrides: Default::default(),
                    })?;
                self.write_task_handles.insert(
                    tenant_id.to_string(),
                    WriteTaskHandle::new_with_cancellation(handle, cancellation, worker_completion),
                );
                Ok(TenantWriteQueue {
                    sender: queue,
                    index: Arc::clone(index),
                })
            })?;
        Ok(entry.clone())
    }

    /// Add documents to a tenant's index.
    ///
    /// Creates a writer, adds documents, and commits immediately.
    /// For production, this should be batched via background commit thread.
    pub fn add_documents_insert(&self, tenant_id: &str, docs: Vec<Document>) -> Result<TaskInfo> {
        self.add_documents_inner(tenant_id, docs, false, false)
    }

    pub fn add_documents(&self, tenant_id: &str, docs: Vec<Document>) -> Result<TaskInfo> {
        self.add_documents_inner(tenant_id, docs, true, false)
    }

    #[cfg(feature = "s3-snapshots")]
    pub fn enqueue_ha_settings_operation<F, Fut>(
        &self,
        tenant: &str,
        operation: F,
    ) -> Result<TaskInfo>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let generation = self
            .ha_log()
            .ok_or(FlapjackError::WriteNotApplied)?
            .admission_generation(tenant)
            .map_err(FlapjackError::write_not_applied)?;
        let mut task = TaskInfo::new(
            format!("task_{}_{}", tenant, uuid::Uuid::new_v4()),
            self.next_numeric_task_id(tenant),
            1,
        );
        task.ha_registration_generation = Some(generation);
        self.task_queue
            .enqueue_operation(task.clone(), tenant, operation(task.id.clone()))?;
        Ok(task)
    }

    #[cfg(feature = "s3-snapshots")]
    pub async fn settle_ha_accepted_tasks(&self, tenant: &str) -> Result<()> {
        let log = self.ha_log().ok_or(FlapjackError::WriteAckTimeout)?;
        let generation = log.admission_generation(tenant)?;
        let deadline = log.write_deadline();
        let prefix = format!("task_{tenant}_");
        let pending: Vec<_> = self
            .tasks
            .iter()
            .filter(|entry| {
                entry.key().starts_with(&prefix)
                    && entry.ha_registration_generation == Some(generation)
                    && !Self::is_task_terminal(&entry.status)
            })
            .map(|entry| entry.id.clone())
            .collect();
        #[cfg(any(test, feature = "fault-injection"))]
        if let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_SETTLE_PENDING_FILE") {
            crate::index::utils::atomic_write(
                std::path::Path::new(&path),
                pending.len().to_string().as_bytes(),
            )?;
        }
        for id in pending {
            // Another client's validation failure, rejection or eviction is
            // settled work. This barrier keeps its own deadline and authority.
            let _ = tokio::time::timeout_at(deadline, self.wait_for_write_durable(&id))
                .await
                .map_err(|_| FlapjackError::WriteAckTimeout)?;
            log.validate_admission_generation(tenant, generation)?;
        }
        Ok(())
    }

    /// Ensure and observe the canonical worker without closing its sender or
    /// cancelling it. Capture under the publication pin before admitting metadata;
    /// an empty registered index may not have created its lazy worker yet.
    #[cfg(feature = "s3-snapshots")]
    pub fn ha_settings_worker_completion(
        &self,
        tenant: &str,
    ) -> Result<impl std::future::Future<Output = Result<()>> + Send + 'static> {
        let index = self.get_or_load(tenant)?;
        self.get_or_create_write_queue(tenant, &index)?;
        let handle = self
            .write_task_handles
            .get(tenant)
            .map(|handle| handle.clone())
            .ok_or_else(|| FlapjackError::Io("settings write worker is missing".into()))?;
        let tenant = tenant.to_owned();
        Ok(async move { handle.drain(tenant).await })
    }

    #[cfg(feature = "s3-snapshots")]
    pub async fn finish_ha_settings_locally<F>(
        &self,
        source: &str,
        destination: &str,
        worker_done: F,
        context: Option<&crate::index::ha_log::HaIndexContext>,
    ) -> Result<()>
    where
        F: std::future::Future<Output = Result<()>> + Send,
    {
        let result = tokio::select! {
            result = self.await_task_terminal(source, None) => result,
            result = worker_done => self.settle_ha_settings_worker_exit(source, context, result),
        };
        match result {
            Ok(()) => {}
            // Eviction after a row may have committed cannot prove a no-row failure.
            Err(FlapjackError::TaskNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        let source = match self.get_task(source) {
            Ok(task) => task,
            Err(FlapjackError::TaskNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let target = match self.get_task(destination) {
            Ok(task) => task,
            Err(FlapjackError::TaskNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        for alias in [destination.to_owned(), target.numeric_id.to_string()] {
            self.tasks.alter(&alias, |_, mut task| {
                if task.id == target.id {
                    task.committed_oplog_seqs = source.committed_oplog_seqs.clone();
                    task.received_documents = 1;
                }
                task
            });
        }
        Ok(())
    }

    #[cfg(feature = "s3-snapshots")]
    fn settle_ha_settings_worker_exit(
        &self,
        source: &str,
        context: Option<&crate::index::ha_log::HaIndexContext>,
        worker_result: Result<()>,
    ) -> Result<()> {
        // Always re-read the canonical id after the exact worker has ended.
        // Numeric aliases may still say Enqueued after processing has started.
        let task = self.get_task(source)?;
        match &task.status {
            TaskStatus::Succeeded => Self::validate_completed_write(&task),
            TaskStatus::Failed(message) => Err(Self::error_from_terminal_task_failure(message)),
            TaskStatus::Enqueued | TaskStatus::Processing => {
                let error = worker_result.err().unwrap_or_else(|| {
                    FlapjackError::Io("settings write worker ended before completion".into())
                });
                let status = if task.status == TaskStatus::Enqueued {
                    // This worker never began the metadata action: no row exists.
                    TaskStatus::Failed(error.to_string())
                } else {
                    // A panic after append is uncertain. Hold only the captured
                    // registration, and finish without a publication certificate.
                    if let Some(context) = context.filter(|context| {
                        task.ha_registration_generation == Some(context.generation())
                    }) {
                        context.fail(&error);
                    }
                    TaskStatus::Succeeded
                };
                for alias in [source.to_owned(), task.numeric_id.to_string()] {
                    self.tasks.alter(&alias, |_, mut current| {
                        if current.id == task.id {
                            current.status = status.clone();
                            current.committed_oplog_seqs = None;
                        }
                        current
                    });
                }
                if matches!(status, TaskStatus::Failed(_)) {
                    Err(error)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Clear only record-vector data; keep every index resource and log coordinate.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn clear_ha_record_vectors(&self, tenant: &str) -> Result<()> {
        #[cfg(feature = "vector-search")]
        self.vector_indices.remove(tenant);
        let path = self.base_path.join(tenant);
        match std::fs::remove_dir_all(path.join(crate::index::write_queue::PERSISTED_VECTORS_DIR)) {
            Ok(()) => crate::index::utils::sync_directory(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// HA recovery is a sequential log, not peer conflict resolution. Distinct
    /// IDs commute within an operation; repeating an ID starts the next one so
    /// the queue cannot move its delete ahead of an earlier staged add.
    #[cfg(feature = "s3-snapshots")]
    pub async fn replay_ha_entries(
        &self,
        tenant: &str,
        entries: &[crate::index::oplog::OpLogEntry],
    ) -> Result<()> {
        // Startup restore owns an isolated manager and cannot be retried inside
        // the serving process. Live application supplies its persistent owner.
        self.replay_ha_entries_owned(tenant, entries, &mut None)
            .await
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) async fn replay_ha_entries_owned(
        &self,
        tenant: &str,
        entries: &[crate::index::oplog::OpLogEntry],
        pending: &mut Option<HaReplayTask>,
    ) -> Result<()> {
        self.raise_ha_task_floor(crate::index::ha_log::task_numbers::max_number(entries)?)?;
        let index = self.get_or_load(tenant)?;
        // A cancelled waiter may have admitted work which still owns the queue.
        // Join that exact task BEFORE choosing a suffix from committed_seq.
        self.settle_ha_replay_task(tenant, pending).await?;
        let committed = self
            .get_existing_oplog(tenant)?
            .map(|log| log.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        let mut start = entries.partition_point(|entry| entry.seq <= committed);
        if let Some(first) = entries.get(start) {
            if committed.checked_add(1) != Some(first.seq) {
                return Err(FlapjackError::InvalidDocument(
                    "HA replay suffix is not contiguous with committed state".into(),
                ));
            }
        }
        while start < entries.len() {
            if crate::index::ha_log::metadata::is_metadata(&entries[start].op_type)
                && entries[start].op_type != "task_complete"
            {
                let entry = &entries[start];
                let action = crate::index::ha_log::metadata::MetadataAction {
                    operation: entry.op_type.clone(),
                    payload: entry.payload.clone(),
                    replay: Some(entry.clone()),
                    client: None,
                };
                let task = self
                    .admit_ha_replay_actions(
                        tenant,
                        &index,
                        vec![WriteAction::HaMetadata(Box::new(action))],
                    )
                    .await?;
                *pending = Some(HaReplayTask {
                    id: task.id,
                    source_seq: entry.seq,
                });
                self.settle_ha_replay_task(tenant, pending).await?;
                start += 1;
                continue;
            }
            let mut seen = std::collections::HashSet::new();
            let mut actions = Vec::new();
            let mut end = start;
            for entry in &entries[start..] {
                if crate::index::ha_log::metadata::is_metadata(&entry.op_type)
                    && entry.op_type != "task_complete"
                {
                    break;
                }
                let mut origin =
                    ReplicatedWriteOrigin::new(entry.timestamp_ms, entry.node_id.clone())
                        .with_origin_seq(entry.seq);
                origin.ha_task =
                    crate::index::ha_log::task_numbers::TaskFrame::read(&entry.payload)?
                        .map(Box::new);
                if crate::index::snapshot::HaSnapshotStage::retry_enabled() {
                    origin.ha_retry_row =
                        crate::index::ha_log::task_numbers::retry_results::RowMark::read(
                            &entry.payload,
                        )?;
                    origin.ha_retry =
                        crate::index::ha_log::task_numbers::retry_results::read(&entry.payload)?
                            .map(Box::new);
                }
                let action = match entry.op_type.as_str() {
                    "task_complete" => WriteAction::HaMetadata(Box::new(
                        crate::index::ha_log::metadata::MetadataAction {
                            operation: entry.op_type.clone(),
                            payload: entry.payload.clone(),
                            replay: Some(entry.clone()),
                            client: None,
                        },
                    )),
                    "upsert" => {
                        let body = entry.payload.get("body").ok_or_else(|| {
                            FlapjackError::InvalidDocument("HA upsert has no body".into())
                        })?;
                        let doc = Document::from_json(body)?;
                        if !seen.insert(doc.id.clone()) {
                            break;
                        }
                        WriteAction::UpsertWithOrigin { doc, origin }
                    }
                    "delete" => {
                        let object_id = entry
                            .payload
                            .get("objectID")
                            .and_then(|id| id.as_str())
                            .ok_or_else(|| {
                                FlapjackError::InvalidDocument("HA delete has no ID".into())
                            })?
                            .to_owned();
                        if !seen.insert(object_id.clone()) {
                            break;
                        }
                        WriteAction::DeleteWithOrigin { object_id, origin }
                    }
                    _ => {
                        return Err(FlapjackError::InvalidDocument(
                            "unsupported HA log entry".into(),
                        ))
                    }
                };
                actions.push(action);
                end += 1;
            }
            let task = self
                .admit_ha_replay_actions(tenant, &index, actions)
                .await?;
            let applied = entries[end - 1].seq;
            // No await occurs between durable admission and recording its owner.
            *pending = Some(HaReplayTask {
                id: task.id,
                source_seq: applied,
            });
            self.settle_ha_replay_task(tenant, pending).await?;
            #[cfg(any(test, feature = "fault-injection"))]
            if self.ha_log().is_some()
                && std::env::var("FLAPJACK_HA_TEST_PAUSE_AFTER_REPLAY_SEQ")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    == Some(applied)
            {
                tracing::warn!("HA replay paused after committed source sequence {applied}");
                std::future::pending::<()>().await;
            }
            start = end;
        }
        Ok(())
    }

    #[cfg(feature = "s3-snapshots")]
    async fn admit_ha_replay_actions(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        actions: Vec<WriteAction>,
    ) -> Result<TaskInfo> {
        let context = self
            .get_existing_oplog(tenant)?
            .and_then(|oplog| oplog.ha_pipeline_context());
        let deadline = context.map(|context| Instant::now() + context.config().ack_timeout);
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(FlapjackError::WriteAckTimeout);
            }
            if let Some(context) = self
                .get_existing_oplog(tenant)?
                .and_then(|oplog| oplog.ha_index_context())
            {
                context.pipeline_check()?;
            }
            match self
                .admit_write_actions_wait(
                    tenant,
                    index,
                    actions.clone(),
                    WriteAdmissionMode::HaReplay,
                    None,
                )
                .await
            {
                // These errors precede task allocation and durable admission.
                // Retry the same ordered actions without bypassing pressure or
                // publication fences. Once admitted, the caller retains its owner.
                Err(FlapjackError::IndexPaused(_) | FlapjackError::QueueFull) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                result => return result,
            }
        }
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) async fn settle_ha_replay_task(
        &self,
        tenant: &str,
        pending: &mut Option<HaReplayTask>,
    ) -> Result<()> {
        let Some(owner) = pending.as_ref() else {
            return Ok(());
        };
        if let Some(context) = self
            .get_existing_oplog(tenant)?
            .and_then(|oplog| oplog.ha_index_context())
        {
            loop {
                context.pipeline_check()?;
                let task = self.get_task(&owner.id)?;
                if matches!(task.status, TaskStatus::Succeeded | TaskStatus::Failed(_)) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        } else {
            self.await_task_terminal(&owner.id, None).await?;
        }
        let task = self.get_task(&owner.id)?;
        if task.status != TaskStatus::Succeeded || task.rejected_count != 0 {
            return Err(FlapjackError::InvalidDocument(
                "HA replay rejected a row".into(),
            ));
        }
        let committed = self
            .get_existing_oplog(tenant)?
            .map(|log| log.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        if committed != owner.source_seq {
            return Err(FlapjackError::InvalidDocument(
                "HA replay changed source sequence coordinates".into(),
            ));
        }
        *pending = None;
        Ok(())
    }

    /// Queue replicated documents whose legacy admission format has no origin tuple.
    ///
    /// New replication writes use `add_documents_for_replication_with_origins`;
    /// this path remains for durable replay compatibility.
    pub fn add_documents_for_replication(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        self.add_documents_inner(tenant_id, docs, true, true)
    }

    pub fn add_documents_for_replication_with_origins(
        &self,
        tenant_id: &str,
        docs: Vec<(Document, ReplicatedWriteOrigin)>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = docs
            .into_iter()
            .map(|(doc, origin)| WriteAction::UpsertWithOrigin { doc, origin })
            .collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    /// Core document-add path: load the tenant index, create a task, evict stale
    /// tasks, and send the selected add/upsert `WriteOp` to the write
    /// queue. Returns `QueueFull` on backpressure.
    fn add_documents_inner(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
        upsert: bool,
        legacy_replication_without_origin: bool,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;

        let actions = if upsert {
            if legacy_replication_without_origin {
                docs.into_iter()
                    .map(WriteAction::UpsertNoLwwUpdate)
                    .collect()
            } else {
                docs.into_iter().map(WriteAction::Upsert).collect()
            }
        } else {
            docs.into_iter().map(WriteAction::Add).collect()
        };
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    /// Admit a request's deletes, saves and partial updates as one queue
    /// operation, applied in that order. Deletes and saves name different
    /// records; the write thread merges each record's patches onto its newest
    /// state, including a delete or save of it here. This reuses ordinary
    /// admission/finalization; callers wait only afterwards. Test-only: the
    /// HTTP routes must use `apply_document_changes_wait`, or partial updates
    /// on the HA pipeline get 429 while other HA writes wait for queue space.
    #[cfg(test)]
    pub(crate) fn apply_document_changes(
        &self,
        tenant_id: &str,
        deletes: Vec<String>,
        docs: Vec<Document>,
        patches: Vec<crate::index::partial_update::RecordPatches>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = document_change_actions(deletes, docs, patches);
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    /// `apply_document_changes` for the HTTP routes. With the HA pipeline on,
    /// a full queue waits for a slot within the write deadline like the other
    /// HA writes: freed slots go to queued waiters first, so a nonblocking try
    /// would be refused while any wait. Otherwise it is the same admission.
    pub async fn apply_document_changes_wait(
        &self,
        tenant_id: &str,
        deletes: Vec<String>,
        docs: Vec<Document>,
        patches: Vec<crate::index::partial_update::RecordPatches>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        // Read the bases here, as a save's caller does, so the write thread
        // reads only those that changed before it stages the patches.
        let (index, patches) = tokio::task::spawn_blocking(move || {
            crate::index::write_queue::patches::read_patch_bases(&index, &patches)
                .map(|()| (index, patches))
        })
        .await
        .map_err(|error| FlapjackError::Io(format!("patch base read failed: {error}")))??;
        let actions = document_change_actions(deletes, docs, patches);
        let mode = WriteAdmissionMode::Live;
        self.admit_write_actions_wait(tenant_id, &index, actions, mode, None)
            .await
    }

    /// Queue document deletions by object ID. Creates a task and sends `Delete`
    /// actions to the tenant's write queue.
    pub fn delete_documents(&self, tenant_id: &str, object_ids: Vec<String>) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;

        let actions = object_ids.into_iter().map(WriteAction::Delete).collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    /// Test-only seam: abort a tenant's write task to simulate a restart after
    /// enqueue and before durable commit acknowledgment.
    ///
    /// Returns `true` when a task handle existed and was aborted; `false` when no
    /// active task handle was registered for the tenant.
    pub fn abort_tenant_write_task_for_test(&self, tenant_id: &str) -> bool {
        if let Some((_, handle)) = self.write_task_handles.remove(tenant_id) {
            handle.abort();
            true
        } else {
            false
        }
    }

    /// Test-only seam: snapshot string-keyed write tasks for one tenant so
    /// integration tests can synchronize on "task accepted and queued" before
    /// inducing a write-task abort.
    pub fn tenant_tasks_snapshot_for_test(&self, tenant_id: &str) -> Vec<TaskInfo> {
        let prefix = format!("task_{}_", tenant_id);
        let mut tasks: Vec<TaskInfo> = self
            .tasks
            .iter()
            .filter(|entry| entry.key().starts_with(&prefix))
            .map(|entry| entry.value().clone())
            .collect();
        tasks.sort_by_key(|task| task.created_at);
        tasks
    }

    /// Queue replicated deletes whose legacy admission format has no origin tuple.
    ///
    /// New replication writes use `delete_documents_for_replication_with_origins`;
    /// this path remains for durable replay compatibility.
    pub fn delete_documents_for_replication(
        &self,
        tenant_id: &str,
        object_ids: Vec<String>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;

        let actions = object_ids
            .into_iter()
            .map(WriteAction::DeleteNoLwwUpdate)
            .collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    pub fn delete_documents_for_replication_with_origins(
        &self,
        tenant_id: &str,
        deletes: Vec<(String, ReplicatedWriteOrigin)>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;

        let actions = deletes
            .into_iter()
            .map(|(object_id, origin)| WriteAction::DeleteWithOrigin { object_id, origin })
            .collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Live)
    }

    /// Queue a segment compaction for the tenant. Creates a task and sends a
    /// single `Compact` action to the write queue.
    pub fn compact_index(&self, tenant_id: &str) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;

        self.admit_write_actions(
            tenant_id,
            &index,
            vec![WriteAction::Compact],
            WriteAdmissionMode::Live,
        )
    }

    /// Durable, ordered local index maintenance; logical settings replication
    /// remains with the settings mutation's existing oplog owner.
    pub fn rebuild_facets(&self, tenant: &str, settings: IndexSettings) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant)?;
        self.admit_write_actions(
            tenant,
            &index,
            vec![WriteAction::RebuildFacets(Box::new(settings))],
            WriteAdmissionMode::Durable,
        )
    }

    pub async fn wait_for_facet_rebuild(&self, task_id: &str) -> Result<()> {
        self.await_task_terminal(task_id, None).await
    }

    /// Exercise admission with a view opened before a test-controlled fence ends.
    #[cfg(test)]
    pub(super) fn admit_loaded_documents_for_test(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        documents: Vec<Document>,
    ) -> Result<TaskInfo> {
        self.admit_write_actions(
            tenant,
            index,
            documents.into_iter().map(WriteAction::Upsert).collect(),
            WriteAdmissionMode::Live,
        )
    }

    /// TODO: Document IndexManager.admit_write_actions.
    fn admit_write_actions(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        actions: Vec<WriteAction>,
        mode: WriteAdmissionMode,
    ) -> Result<TaskInfo> {
        self.admit_write_actions_reserved(tenant, index, actions, mode, None, None)
    }

    fn admit_write_actions_reserved(
        &self,
        tenant_id: &str,
        index: &Arc<Index>,
        actions: Vec<WriteAction>,
        admission_mode: WriteAdmissionMode,
        reservation: Option<ReservedWrite<'_>>,
        expected_generation: Option<uuid::Uuid>,
    ) -> Result<TaskInfo> {
        if reservation.is_none() {
            crate::index::write_queue::timing::admission_started();
        }
        #[cfg(feature = "s3-snapshots")]
        let ha_generation = if !matches!(admission_mode, WriteAdmissionMode::HaReplay) {
            self.ha_log
                .get()
                .map(|log| log.admission_generation(tenant_id))
                .transpose()
                .map_err(FlapjackError::write_not_applied)?
        } else {
            None
        };
        #[cfg(not(feature = "s3-snapshots"))]
        let ha_generation: Option<uuid::Uuid> = None;
        if (expected_generation.is_some() && expected_generation != ha_generation)
            || reservation
                .as_ref()
                .is_some_and(|reserved| reserved.generation != ha_generation)
        {
            return Err(FlapjackError::WriteNotApplied);
        }
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "write-resolved");
        let target = publication::PublicationTarget::new(tenant_id)?;
        let observed_epoch = match reservation.as_ref() {
            Some(reservation) => reservation.epoch,
            None => publication::capture_publication_epoch(&self.base_path, &target)
                .map_err(|error| Self::admission_epoch_error(tenant_id, error))?,
        };
        #[cfg(test)]
        Self::run_write_admission_checkpoint_for_test(
            tenant_id,
            WriteAdmissionCheckpoint::Captured,
        );
        crate::index::write_queue::backpressure::ensure_bulk_admission_allowed(
            &self.base_path,
            tenant_id,
            index,
        )?;
        if let Some(queue) = self.write_queues.get(tenant_id).map(|queue| queue.clone()) {
            // Preserve the pre-admission API contract from `try_send`: callers can retry
            // both capacity pressure and a queue consumer that is being restarted.
            let permit = match reservation {
                Some(reservation) => reservation.permit,
                None => queue
                    .sender
                    .try_reserve()
                    .map_err(|_| FlapjackError::QueueFull)?,
            };
            let admission_guard = publication::try_validate_publication_epoch_admission(
                &self.base_path,
                &target,
                observed_epoch,
            )
            .map_err(|error| Self::admission_epoch_error(tenant_id, error))?;
            #[cfg(test)]
            Self::run_write_admission_checkpoint_for_test(
                tenant_id,
                WriteAdmissionCheckpoint::Validated,
            );
            self.validate_ha_admission(tenant_id, index, ha_generation)?;
            return self.send_admitted_write(
                tenant_id,
                actions,
                admission_mode,
                admission_guard,
                permit,
                ha_generation,
            );
        }
        let admission_guard = publication::try_validate_publication_epoch_admission(
            &self.base_path,
            &target,
            observed_epoch,
        )
        .map_err(|error| Self::admission_epoch_error(tenant_id, error))?;
        #[cfg(test)]
        Self::run_write_admission_checkpoint_for_test(
            tenant_id,
            WriteAdmissionCheckpoint::Validated,
        );
        self.validate_ha_admission(tenant_id, index, ha_generation)?;
        // A queue is made only from the index reads are served from. The
        // caller's copy may predate a quiesce, delete or replacement.
        let current = self.get_or_load(tenant_id)?;
        if !self
            .loaded
            .get(tenant_id)
            .is_some_and(|cached| Arc::ptr_eq(cached.value(), &current))
        {
            // Only a load under a pending quiesce fence returns an uncached
            // copy; the fence is about to drain and clear this tenant.
            return Err(FlapjackError::IndexPaused(tenant_id.to_string()));
        }
        let tx = self.get_or_create_write_queue(tenant_id, &current)?.sender;
        // Preserve the pre-admission API contract from `try_send`: callers can retry
        // both capacity pressure and a queue consumer that is being restarted.
        let permit = match reservation {
            Some(reservation) => reservation.permit,
            None => tx.try_reserve().map_err(|_| FlapjackError::QueueFull)?,
        };

        self.send_admitted_write(
            tenant_id,
            actions,
            admission_mode,
            admission_guard,
            permit,
            ha_generation,
        )
    }

    /// The opt-in pipeline reserves without a publication pin, then enters
    /// the same admission owner with its original epoch, generation and permit.
    async fn admit_write_actions_wait(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        actions: Vec<WriteAction>,
        mode: WriteAdmissionMode,
        expected_generation: Option<uuid::Uuid>,
    ) -> Result<TaskInfo> {
        #[cfg(feature = "s3-snapshots")]
        let context = if self.ha_log().is_none() && !matches!(mode, WriteAdmissionMode::HaReplay) {
            None
        } else {
            self.get_existing_oplog(tenant)?
                .and_then(|oplog| oplog.ha_pipeline_context())
        };
        #[cfg(feature = "s3-snapshots")]
        let pipeline = context.is_some()
            || self
                .ha_log()
                .is_some_and(|log| log.config.pipeline_enabled());
        #[cfg(not(feature = "s3-snapshots"))]
        let pipeline = false;
        if !pipeline {
            return self.admit_write_actions_reserved(
                tenant,
                index,
                actions,
                mode,
                None,
                expected_generation,
            );
        }
        crate::index::write_queue::timing::admission_started();
        #[cfg(feature = "s3-snapshots")]
        let generation = if matches!(mode, WriteAdmissionMode::HaReplay) {
            None
        } else {
            Some(
                self.ha_log()
                    .ok_or(FlapjackError::WriteNotApplied)?
                    .admission_generation(tenant)
                    .map_err(FlapjackError::write_not_applied)?,
            )
        };
        #[cfg(not(feature = "s3-snapshots"))]
        let generation = None;
        if expected_generation.is_some() && expected_generation != generation {
            return Err(FlapjackError::WriteNotApplied);
        }
        let target = publication::PublicationTarget::new(tenant)?;
        let epoch = publication::capture_publication_epoch(&self.base_path, &target)
            .map_err(|error| Self::admission_epoch_error(tenant, error))?;
        let queue = {
            let _guard = publication::try_validate_publication_epoch_admission(
                &self.base_path,
                &target,
                epoch,
            )
            .map_err(|error| Self::admission_epoch_error(tenant, error))?;
            self.validate_ha_admission(tenant, index, generation)?;
            if !self
                .loaded
                .get(tenant)
                .is_some_and(|current| Arc::ptr_eq(current.value(), index))
            {
                return Err(FlapjackError::IndexPaused(tenant.to_owned()));
            }
            crate::index::write_queue::backpressure::ensure_bulk_admission_allowed(
                &self.base_path,
                tenant,
                index,
            )?;
            self.get_or_create_write_queue(tenant, index)?
        };
        #[cfg(feature = "s3-snapshots")]
        let context = context.ok_or(FlapjackError::WriteNotApplied)?;
        #[cfg(feature = "s3-snapshots")]
        let deadline = self.ha_log().map_or_else(
            || Instant::now() + context.config().ack_timeout,
            |log| log.write_deadline(),
        );
        #[cfg(not(feature = "s3-snapshots"))]
        let deadline = Instant::now() + Self::durable_write_timeout();
        let reserve = async {
            #[cfg(feature = "s3-snapshots")]
            let _waiter = context.reserve_admission_waiter()?;
            #[cfg(feature = "s3-snapshots")]
            {
                context.pipeline_check()?;
                tokio::select! {
                    biased;
                    _ = context.pipeline_held() => Err(FlapjackError::IndexPaused(tenant.to_owned())),
                    permit = queue.sender.reserve() => permit.map_err(|_| FlapjackError::IndexPaused(tenant.to_owned())),
                }
            }
            #[cfg(not(feature = "s3-snapshots"))]
            queue
                .sender
                .reserve()
                .await
                .map_err(|_| FlapjackError::IndexPaused(tenant.to_owned()))
        };
        let permit = match queue.sender.try_reserve() {
            Ok(permit) => permit,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                tokio::time::timeout_at(deadline, reserve)
                    .await
                    .map_err(|_| FlapjackError::WriteNotApplied)??
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return Err(FlapjackError::IndexPaused(tenant.to_owned()))
            }
        };
        #[cfg(feature = "s3-snapshots")]
        context.pipeline_check()?;
        self.admit_write_actions_reserved(
            tenant,
            index,
            actions,
            mode,
            Some(ReservedWrite {
                permit,
                epoch,
                generation,
            }),
            None,
        )
    }

    /// Ordered document admission for supported HA routes; ordinary callers
    /// retain their existing nonblocking capacity contract.
    pub async fn admit_ha_document_actions(
        &self,
        tenant: &str,
        actions: Vec<WriteAction>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant)?;
        self.admit_write_actions_wait(tenant, &index, actions, WriteAdmissionMode::Live, None)
            .await
    }

    pub async fn admit_documents_durable_wait(
        &self,
        tenant: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant)?;
        self.admit_write_actions_wait(
            tenant,
            &index,
            docs.into_iter().map(WriteAction::Upsert).collect(),
            WriteAdmissionMode::Durable,
            None,
        )
        .await
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) async fn admit_ha_metadata_action_wait(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        action: crate::index::ha_log::metadata::MetadataAction,
        generation: Option<uuid::Uuid>,
    ) -> Result<TaskInfo> {
        self.admit_write_actions_wait(
            tenant,
            index,
            vec![WriteAction::HaMetadata(Box::new(action))],
            WriteAdmissionMode::Live,
            generation,
        )
        .await
    }

    fn send_admitted_write(
        &self,
        tenant_id: &str,
        actions: Vec<WriteAction>,
        admission_mode: WriteAdmissionMode,
        admission_guard: publication::PublicationEpochAdmissionGuard,
        permit: tokio::sync::mpsc::Permit<'_, WriteOp>,
        ha_generation: Option<uuid::Uuid>,
    ) -> Result<TaskInfo> {
        let numeric_id = self.next_numeric_task_id(tenant_id);
        #[cfg(feature = "s3-snapshots")]
        let internal = actions.iter().any(
            |action| matches!(action, WriteAction::HaMetadata(action) if action.client.is_some()),
        );
        #[cfg(not(feature = "s3-snapshots"))]
        let internal = false;
        let suffix = if internal {
            format!("ha-internal-{}", uuid::Uuid::new_v4())
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let task_id = format!("task_{tenant_id}_{suffix}");
        let received_documents = actions.len();
        let document_write = actions.iter().any(|action| {
            matches!(
                action,
                WriteAction::Add(_)
                    | WriteAction::Upsert(_)
                    | WriteAction::UpsertNoLwwUpdate(_)
                    | WriteAction::UpsertWithOrigin { .. }
                    | WriteAction::Delete(_)
                    | WriteAction::DeleteNoLwwUpdate(_)
                    | WriteAction::DeleteWithOrigin { .. }
                    | WriteAction::PartialUpdate(_)
            )
        });
        // A patch is merged from what the write thread finds when it runs,
        // so it is never kept on disk to be merged again by a replay.
        let admission_mode = if actions
            .iter()
            .any(|action| matches!(action, WriteAction::PartialUpdate(_)))
        {
            WriteAdmissionMode::Live
        } else {
            admission_mode
        };
        let ticket = WriteAdmissionTicket::new(tenant_id.to_string(), admission_guard.observed());
        let record = WriteAdmissionRecord::new(
            ticket,
            task_id.clone(),
            numeric_id,
            received_documents,
            actions,
        );
        #[cfg(feature = "s3-snapshots")]
        let mut record = record;
        #[cfg(feature = "s3-snapshots")]
        if ha_generation.is_some() && !internal {
            record.ha_retry = crate::index::ha_log::task_numbers::retry_results::bind(
                &record.task_info(),
                ha_generation,
                &record.actions,
            )?;
        }
        let record = match admission_mode {
            WriteAdmissionMode::Live => record,
            #[cfg(feature = "s3-snapshots")]
            WriteAdmissionMode::HaReplay => {
                if self
                    .get_existing_oplog(tenant_id)?
                    .is_some_and(|oplog| oplog.ha_pipeline_context().is_some())
                {
                    record
                } else {
                    self.get_or_create_admission_store(tenant_id)?
                        .append_record(record)?
                }
            }
            WriteAdmissionMode::Durable => {
                #[cfg(feature = "s3-snapshots")]
                let pipeline = self
                    .get_existing_oplog(tenant_id)?
                    .is_some_and(|oplog| oplog.ha_pipeline_context().is_some());
                #[cfg(not(feature = "s3-snapshots"))]
                let pipeline = false;
                if pipeline {
                    record
                } else {
                    self.get_or_create_admission_store(tenant_id)?
                        .append_record(record)?
                }
            }
        };
        let mut task = record.task_info();
        if document_write {
            task.write_timing = crate::index::write_queue::timing::admitted(
                tenant_id,
                &task.id,
                task.numeric_id,
                received_documents,
            );
        }
        task.ha_registration_generation = ha_generation;
        self.task_retention
            .insert(&self.tasks, tenant_id, task.clone(), MAX_TASKS_PER_TENANT);

        permit.send(record.write_op());
        drop(admission_guard);
        Ok(task)
    }

    fn validate_ha_admission(
        &self,
        tenant: &str,
        index: &Arc<Index>,
        generation: Option<uuid::Uuid>,
    ) -> Result<()> {
        #[cfg(feature = "s3-snapshots")]
        if let Some(generation) = generation {
            self.ha_log
                .get()
                .ok_or(FlapjackError::WriteNotApplied)?
                .validate_admission_generation(tenant, generation)
                .map_err(FlapjackError::write_not_applied)?;
            if !self
                .loaded
                .get(tenant)
                .is_some_and(|current| Arc::ptr_eq(current.value(), index))
            {
                // The read may have begun fenced and outlived quiesce. No
                // ticket or effect exists yet: require a fresh canonical load,
                // with the same typed refusal as a stale publication epoch.
                return Err(FlapjackError::IndexPaused(tenant.to_owned()));
            }
        }
        #[cfg(not(feature = "s3-snapshots"))]
        let _ = (tenant, index, generation);
        Ok(())
    }

    pub(crate) fn admission_epoch_error(
        tenant_id: &str,
        error: publication::PublicationEpochAdmissionError,
    ) -> FlapjackError {
        match error {
            publication::PublicationEpochAdmissionError::Busy
            | publication::PublicationEpochAdmissionError::Stale { .. } => {
                FlapjackError::IndexPaused(tenant_id.to_string())
            }
            publication::PublicationEpochAdmissionError::Epoch(
                publication::PublicationEpochError::CorruptState { path },
            ) => FlapjackError::Io(format!(
                "publication epoch admission evidence is corrupt for {tenant_id} at {}",
                path.display()
            )),
            publication::PublicationEpochAdmissionError::Epoch(
                publication::PublicationEpochError::Io { path, source },
            ) => FlapjackError::Io(format!(
                "publication epoch admission evidence failed for {tenant_id} at {}: {source}",
                path.display()
            )),
            publication::PublicationEpochAdmissionError::Epoch(error) => FlapjackError::Io(
                format!("publication epoch admission failed for {tenant_id}: {error}"),
            ),
        }
    }

    /// Resolve the durable-write deadline from `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS`,
    /// falling back to [`DEFAULT_WRITE_DURABLE_TIMEOUT_MS`] when unset or unparseable.
    fn durable_write_timeout() -> Duration {
        #[cfg(any(test, feature = "fault-injection"))]
        if let Ok(timeout) = WRITE_DURABLE_TIMEOUT_FOR_TEST.try_with(|timeout| *timeout) {
            return timeout;
        }
        let ms = std::env::var("FLAPJACK_WRITE_DURABLE_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_WRITE_DURABLE_TIMEOUT_MS);
        Duration::from_millis(ms)
    }

    /// Single terminal-status loop for unbounded sync calls and bounded durable
    /// calls. A deadline invokes the fail-closed timeout policy; terminal failures
    /// preserve their underlying 5xx error.
    async fn await_task_terminal(&self, task_id: &str, timeout: Option<Duration>) -> Result<()> {
        self.await_task_progress(task_id, timeout, false).await
    }

    /// NUMBERING's exact certificate is sufficient to start the S3 wait. A
    /// task is still not published until the existing APPLY completion path.
    async fn await_task_progress(
        &self,
        task_id: &str,
        timeout: Option<Duration>,
        numbered: bool,
    ) -> Result<()> {
        let mut idle_deadline = timeout.map(|d| Instant::now() + d);
        let mut last_progress = None;
        loop {
            let status = self.get_task(task_id)?;
            let current_progress = DurableWriteProgress::from_task(&status);
            if last_progress
                .as_ref()
                .is_some_and(|previous| current_progress.advanced_beyond(previous))
            {
                idle_deadline = timeout.map(|d| Instant::now() + d);
            }
            last_progress = Some(current_progress);

            match &status.status {
                TaskStatus::Enqueued | TaskStatus::Processing => {
                    #[cfg(test)]
                    if let Some(tenant) = Self::tenant_id_from_task_key(task_id) {
                        self.cache_load_checkpoint(tenant, "pending-write");
                    }
                    #[cfg(feature = "s3-snapshots")]
                    if let Some(context) = status
                        .ha_registration_generation
                        .and_then(|_| Self::tenant_id_from_task_key(task_id))
                        .and_then(|tenant| self.get_oplog(tenant))
                        .and_then(|oplog| oplog.ha_index_context())
                        .filter(|context| {
                            status.ha_registration_generation == Some(context.generation())
                        })
                    {
                        // A held admitted write remains ambiguous and retryable.
                        // Internal replay diagnostics use the raw hold error;
                        // client waiters retain the HA 503 refusal contract.
                        context
                            .pipeline_check()
                            .map_err(|_| FlapjackError::WriteAckTimeout)?;
                    }
                    if numbered && status.committed_oplog_seqs.is_some() {
                        return Self::validate_completed_write(&status);
                    }
                    if let Some(deadline) = idle_deadline {
                        if Instant::now() >= deadline {
                            return self.resolve_durable_write_timeout(&status).await;
                        }
                    }
                    tokio::time::sleep_until(Instant::now() + WRITE_DURABLE_POLL_INTERVAL).await;
                }
                TaskStatus::Succeeded => {
                    // Sweep terminal overflow as soon as a write reaches completion so
                    // idle tenants do not stay above retention cap until another write.
                    if let Some(tenant_id) = Self::tenant_id_from_task_key(task_id) {
                        self.task_retention.refresh(
                            &self.tasks,
                            tenant_id,
                            status.clone(),
                            MAX_TASKS_PER_TENANT,
                        );
                    }
                    // A committed batch may contain rejected records. Waiting
                    // for it must not turn those rejected writes into HTTP200,
                    // including when settings changed after request preflight.
                    return Self::validate_completed_write(&status);
                }
                TaskStatus::Failed(e) => {
                    if let Some(tenant_id) = Self::tenant_id_from_task_key(task_id) {
                        self.task_retention.refresh(
                            &self.tasks,
                            tenant_id,
                            status.clone(),
                            MAX_TASKS_PER_TENANT,
                        );
                    }
                    return Err(Self::error_from_terminal_task_failure(e));
                }
            }
        }
    }

    /// Resolve a timed-out write without returning a failure that recovery can contradict.
    ///
    /// A stopped, non-terminal task is an uncommitted task whose original
    /// compensation failed. Retrying the canonical compensation seam makes a 503
    /// safe when cleanup now succeeds. If cleanup still fails, durable admission
    /// remains the source of truth and the write is acknowledged for replay.
    async fn resolve_durable_write_timeout(&self, task: &TaskInfo) -> Result<()> {
        let Some(tenant_id) = Self::tenant_id_from_task_key(&task.id) else {
            return Err(FlapjackError::WriteAckTimeout);
        };
        if let Some(handle) = self
            .write_task_handles
            .get(tenant_id)
            .map(|entry| entry.clone())
        {
            if tokio::time::timeout(
                Duration::from_millis(WRITE_DURABLE_FAIL_CLOSED_GRACE_MS),
                handle.drain(tenant_id.to_string()),
            )
            .await
            .is_err()
            {
                return Err(FlapjackError::WriteAckTimeout);
            }
        } else if self
            .write_queues
            .get(tenant_id)
            .is_some_and(|queue| !queue.sender.is_closed())
        {
            return Err(FlapjackError::WriteAckTimeout);
        }

        let current = self.get_task(&task.id)?;
        match &current.status {
            TaskStatus::Succeeded => return Self::validate_completed_write(&current),
            TaskStatus::Failed(message) => {
                return Err(Self::error_from_terminal_task_failure(message))
            }
            TaskStatus::Enqueued | TaskStatus::Processing => {}
        }

        // Only the task's own admission record can replay the write after a
        // failed cleanup; a task admitted without one, or whose own record
        // cannot be read, stays a retryable timeout.
        let replayable = self
            .get_or_create_admission_store(tenant_id)
            .and_then(|store| store.holds_readable_record(&task.id))
            .unwrap_or(false);
        let cleanup_result = self.compensate_stopped_uncommitted_task(tenant_id, &task.id);
        match cleanup_result {
            Ok(()) => Err(FlapjackError::WriteNotApplied),
            Err(error) if !replayable => {
                tracing::error!(tenant_id, task_id = %task.id, %error, "late write compensation failed; no admission record to replay");
                Err(FlapjackError::WriteAckTimeout)
            }
            Err(error) => {
                tracing::error!(
                    tenant_id,
                    task_id = %task.id,
                    %error,
                    "late write compensation failed; acknowledging durable admission for replay"
                );
                Ok(())
            }
        }
    }

    pub(super) fn compensate_stopped_uncommitted_task(
        &self,
        tenant_id: &str,
        task_id: &str,
    ) -> Result<()> {
        let admission_store = self.get_or_create_admission_store(tenant_id)?;
        let oplog = self.get_or_create_oplog_result(tenant_id)?;
        let mut recovery_permit = oplog.acquire_recovery()?;
        let committed_seq = oplog.committed_seq()?.unwrap_or(0);
        let mut task_ids = vec![task_id.to_string()];
        for entry in oplog.read_since(committed_seq)? {
            let entry_task_id = crate::index::oplog::payload_task_id(&entry.payload).ok_or_else(
                || {
                    FlapjackError::Io(format!(
                        "uncommitted oplog row {} has no task identity; stopped-task cleanup cannot certify the tenant suffix",
                        entry.seq
                    ))
                },
            )?;
            task_ids.push(entry_task_id.to_string());
        }
        task_ids.sort_unstable();
        task_ids.dedup();
        crate::index::write_queue::compensate_uncommitted_tasks(
            crate::index::write_queue::DurableReplayState {
                tenant_id,
                admission_store: admission_store.as_ref(),
                oplog: Some(oplog.as_ref()),
            },
            0,
            &task_ids,
        )?;
        recovery_permit.mark_recovered()?;
        // No replay route remains and the worker has ended. Complete every
        // compensated pending task through the normal retention/alias owner.
        for id in &task_ids {
            let Ok(mut task) = self.get_task(id) else {
                continue;
            };
            if Self::tenant_id_from_task_key(&task.id) == Some(tenant_id)
                && matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing)
            {
                task.status = TaskStatus::Failed(COMPENSATED_WRITE_TASK_FAILURE.to_string());
                self.task_retention
                    .refresh(&self.tasks, tenant_id, task, MAX_TASKS_PER_TENANT);
            }
        }
        Ok(())
    }

    /// Bounded durable wait used by HTTP handlers. They retain the enqueued task
    /// while waiting, so failures preserve their `taskID`.
    ///
    /// `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS` owns the deadline. A stopped task returns
    /// 503 only after its replay routes are removed; persistent cleanup failure is
    /// acknowledged for recovery. Active writes retain the ambiguous timeout.
    pub async fn wait_for_write_durable(&self, task_id: &str) -> Result<()> {
        #[cfg(feature = "s3-snapshots")]
        if let Some(log) = self.ha_log.get() {
            // Do not use resolve_durable_write_timeout's admission-only success.
            // Timeout cancels this waiter, never the queue or the uploader.
            return tokio::time::timeout_at(log.write_deadline(), async {
                if log.config.pipeline_enabled() {
                    self.await_task_progress(task_id, None, true).await?;
                    return log.confirm_client_task(self, task_id).await;
                }
                if let Err(error) = self.await_task_terminal(task_id, None).await {
                    if matches!(&error, FlapjackError::Tantivy(message) if message.contains("Failed to acquire Lockfile: LockBusy")) {
                        let task = self.get_task(task_id)?;
                        if let (Some(tenant), Some(generation), Some(manager)) = (
                            Self::tenant_id_from_task_key(task_id),
                            task.ha_registration_generation,
                            self.self_weak.upgrade(),
                        ) {
                            return log.recover_client_writer_lock(&manager, tenant, generation).await;
                        }
                    }
                    return Err(error);
                }
                log.confirm_client_task(self, task_id).await
            })
            .await
            .map_err(|_| crate::index::ha_log::ack_timeout_facts::timeout_error!(log, &self.tasks, task_id, Self::tenant_id_from_task_key(task_id)))?;
        }
        self.await_task_terminal(task_id, Some(Self::durable_write_timeout()))
            .await
    }

    /// Override the deadline only while polling this future, without changing other tasks.
    #[cfg(any(test, feature = "fault-injection"))]
    pub async fn with_durable_write_timeout_for_test<F: std::future::Future>(
        timeout: Duration,
        operation: F,
    ) -> F::Output {
        WRITE_DURABLE_TIMEOUT_FOR_TEST
            .scope(timeout, operation)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_write_durable_with_timeout_for_test(
        &self,
        task_id: &str,
        timeout: Duration,
    ) -> Result<()> {
        self.await_task_terminal(task_id, Some(timeout)).await
    }

    #[cfg(test)]
    pub(crate) async fn add_documents_durable_with_timeout_for_test(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
        timeout: Duration,
    ) -> Result<TaskInfo> {
        let task = self.admit_documents_durable_wait(tenant_id, docs).await?;
        self.wait_for_write_durable_with_timeout_for_test(&task.id, timeout)
            .await?;
        Ok(task)
    }

    #[cfg(test)]
    pub(crate) async fn add_documents_insert_durable_with_timeout_for_test(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
        timeout: Duration,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = docs.into_iter().map(WriteAction::Add).collect();
        let task = self
            .admit_write_actions_wait(
                tenant_id,
                &index,
                actions,
                WriteAdmissionMode::Durable,
                None,
            )
            .await?;
        self.wait_for_write_durable_with_timeout_for_test(&task.id, timeout)
            .await?;
        Ok(task)
    }

    #[cfg(test)]
    pub(crate) fn insert_task_for_test(&self, task: TaskInfo) {
        // Publish as production does, so retention lists it; never evict here.
        let index = Self::tenant_id_from_task_key(&task.id)
            .unwrap_or_default()
            .to_owned();
        self.task_retention
            .insert(&self.tasks, &index, task, usize::MAX);
    }

    /// Persist the write-admission record and enqueue the documents without
    /// waiting for the worker's terminal acknowledgement.
    pub fn admit_documents_durable(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = docs.into_iter().map(WriteAction::Upsert).collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Durable)
    }

    #[cfg(test)]
    pub(crate) fn admit_replicated_documents_durable_for_test(
        &self,
        tenant_id: &str,
        docs: Vec<(Document, ReplicatedWriteOrigin)>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = docs
            .into_iter()
            .map(|(doc, origin)| WriteAction::UpsertWithOrigin { doc, origin })
            .collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Durable)
    }

    /// Add documents and wait until the write queue has durably committed them to
    /// Tantivy, bounded by `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS` (default 30s).
    ///
    /// HTTP add handlers use this instead of fire-and-forget [`add_documents`] so a
    /// 200 response means the write is on disk — closing the PL-13 silent-drop where
    /// an enqueued-but-uncommitted write was ACKed before the consumer committed it.
    /// Returns [`FlapjackError::QueueFull`] (429) on backpressure,
    /// [`FlapjackError::WriteAckTimeout`] (503) while the consumer is active,
    /// [`FlapjackError::WriteNotApplied`] (503) after safe compensation, or the
    /// underlying commit error (5xx). Replication uses its origin-aware terminal
    /// waits so a peer is acknowledged only after finalization.
    pub async fn add_documents_durable(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        let task = self.admit_documents_durable_wait(tenant_id, docs).await?;
        self.wait_for_write_durable(&task.id).await?;
        Ok(task)
    }

    /// Insert documents without upsert delete terms and wait for durable commit.
    ///
    /// Staged bulk builds already require unique object IDs, so they need durable
    /// acknowledgement without paying the delete-term work of online upserts.
    pub async fn add_documents_insert_durable(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        let task = self.admit_documents_insert_durable(tenant_id, docs)?;
        self.wait_for_write_durable(&task.id).await?;
        Ok(task)
    }

    /// Internal staged producers retain this task before observing its outcome.
    /// An acknowledgment timeout must not discard the identity or resend inserts.
    pub fn admit_documents_insert_durable(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = docs.into_iter().map(WriteAction::Add).collect();
        self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Durable)
    }

    /// Delete documents and wait until the write queue has durably committed the
    /// deletes to Tantivy, bounded by `FLAPJACK_WRITE_DURABLE_TIMEOUT_MS`.
    ///
    /// User-thread delete handlers use this so an accepting-node restart yields a
    /// bounded retriable timeout instead of an unbounded hang.
    pub async fn delete_documents_durable(
        &self,
        tenant_id: &str,
        object_ids: Vec<String>,
    ) -> Result<TaskInfo> {
        let index = self.get_or_load(tenant_id)?;
        let actions = object_ids.into_iter().map(WriteAction::Delete).collect();
        let task =
            self.admit_write_actions(tenant_id, &index, actions, WriteAdmissionMode::Durable)?;
        self.wait_for_write_durable(&task.id).await?;
        Ok(task)
    }

    /// Compact an index and wait for the operation to complete.
    pub async fn compact_index_sync(&self, tenant_id: &str) -> Result<()> {
        let task = self.compact_index(tenant_id)?;
        self.await_task_terminal(&task.id, None).await
    }

    /// Insert documents (non-upsert) and poll until the task succeeds or fails.
    /// Async wrapper around `add_documents_insert`.
    pub async fn add_documents_insert_sync(
        &self,
        tenant_id: &str,
        docs: Vec<Document>,
    ) -> Result<()> {
        let task = self.add_documents_insert(tenant_id, docs)?;
        self.await_task_terminal(&task.id, None).await
    }

    pub async fn add_documents_sync(&self, tenant_id: &str, docs: Vec<Document>) -> Result<()> {
        let task = self.add_documents(tenant_id, docs)?;
        self.await_task_terminal(&task.id, None).await
    }

    pub async fn add_documents_sync_for_replication_with_origins(
        &self,
        tenant_id: &str,
        docs: Vec<(Document, ReplicatedWriteOrigin)>,
    ) -> Result<()> {
        let task = self.add_documents_for_replication_with_origins(tenant_id, docs)?;
        self.await_task_terminal(&task.id, None).await
    }

    /// Delete documents and poll until the task succeeds or fails. Async wrapper
    /// around `delete_documents`.
    pub async fn delete_documents_sync(
        &self,
        tenant_id: &str,
        object_ids: Vec<String>,
    ) -> Result<()> {
        let task = self.delete_documents(tenant_id, object_ids)?;
        self.await_task_terminal(&task.id, None).await
    }

    /// Await a legacy replicated delete which carries no origin tuple.
    pub async fn delete_documents_sync_for_replication(
        &self,
        tenant_id: &str,
        object_ids: Vec<String>,
    ) -> Result<()> {
        let task = self.delete_documents_for_replication(tenant_id, object_ids)?;
        self.await_task_terminal(&task.id, None).await
    }

    pub async fn delete_documents_sync_for_replication_with_origins(
        &self,
        tenant_id: &str,
        deletes: Vec<(String, ReplicatedWriteOrigin)>,
    ) -> Result<()> {
        let task = self.delete_documents_for_replication_with_origins(tenant_id, deletes)?;
        self.await_task_terminal(&task.id, None).await
    }
}

fn parse_writer_contention_failure(message: &str) -> Option<(usize, usize)> {
    let details = message.strip_prefix("Too many concurrent writes: ")?;
    let (current, max) = details.split_once(" active, max ")?;
    Some((current.parse().ok()?, max.parse().ok()?))
}

#[cfg(test)]
#[path = "write_mutation_fence_tests.rs"]
mod mutation_fence;

#[cfg(test)]
#[path = "one_index_copy_tests.rs"]
mod one_index_copy_tests;

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[test]
    fn compensation_marker_does_not_certify_an_ambiguous_timeout() {
        assert!(matches!(
            IndexManager::error_from_terminal_task_failure(COMPENSATED_WRITE_TASK_FAILURE),
            FlapjackError::WriteNotApplied
        ));
        assert!(matches!(
            IndexManager::error_from_terminal_task_failure(
                &FlapjackError::WriteAckTimeout.to_string()
            ),
            FlapjackError::Tantivy(_)
        ));
    }

    #[cfg(feature = "s3-snapshots")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn review_timeout_generation_refusal_has_no_unknown_outcome() {
        let root = tempfile::tempdir().unwrap();
        let _credentials = crate::index::ha_log::tests::Credentials::local();
        let (_store, manager, log) =
            crate::index::ha_log::tests::capture_writer_fixture(root.path()).await;
        // Use a token issued by another real HA registration. Reopening the
        // same registration preserves its generation and cannot make it stale.
        let other_root = tempfile::tempdir().unwrap();
        let (_other_store, other_manager, other_log) =
            crate::index::ha_log::tests::capture_writer_fixture(other_root.path()).await;
        let stale_generation = other_log.admission_generation("docs").unwrap();
        assert_ne!(stale_generation, log.admission_generation("docs").unwrap());
        other_manager.graceful_shutdown().await;
        let before = manager
            .tenant_tasks_snapshot_for_test("docs")
            .into_iter()
            .map(|task| task.id)
            .collect::<std::collections::BTreeSet<_>>();
        let index = manager.get_or_load("docs").unwrap();
        let error = manager
            .admit_write_actions_reserved(
                "docs",
                &index,
                vec![WriteAction::Upsert(
                    Document::from_json(&serde_json::json!({"objectID":"refused"})).unwrap(),
                )],
                WriteAdmissionMode::Durable,
                None,
                Some(stale_generation),
            )
            .unwrap_err();
        let after = manager
            .tenant_tasks_snapshot_for_test("docs")
            .into_iter()
            .map(|task| task.id)
            .collect::<std::collections::BTreeSet<_>>();
        let applied = manager.get_document("docs", "refused").unwrap();
        manager.graceful_shutdown().await;
        assert!(matches!(error, FlapjackError::WriteNotApplied), "{error:?}");
        assert_eq!(error.status_code(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(!error.write_outcome_is_unknown(), "{error:?}");
        assert_eq!(after, before);
        assert!(applied.is_none());
    }

    #[tokio::test]
    async fn completed_write_rejections_after_timeout_are_not_acknowledged_as_success() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(temp_dir.path());
        let mut task = TaskInfo::new("task_rejected_timeout_1".into(), 43, 1);
        task.status = TaskStatus::Succeeded;
        task.rejected_count = 1;
        task.rejected_documents.push(crate::types::DocFailure {
            doc_id: "record".into(),
            error: "dimension_mismatch".into(),
            message: "embedder 'test': expected 3 dimensions, got 2".into(),
        });
        manager.insert_task_for_test(task.clone());
        let error = manager
            .resolve_durable_write_timeout(&task)
            .await
            .unwrap_err();
        assert!(matches!(error, FlapjackError::InvalidDocument(_)));
    }
}

#[cfg(all(test, feature = "s3-snapshots"))]
mod ha_replay_restart_tests {
    use super::*;
    use crate::index::oplog::OpLogEntry;

    #[tokio::test]
    async fn slice2_replay_waits_for_pre_admission_backpressure_without_duplicating_rows() {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        let pause = crate::index::write_queue::backpressure::hold_non_improving_pause_for_test(
            root.path(),
            "docs",
        )
        .unwrap();
        let entry = OpLogEntry {
            seq: 1,
            timestamp_ms: 1000,
            node_id: "original-writer".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: serde_json::json!({"objectID":"one","body":{"_id":"one","marker":"replayed"}}),
        };
        let replay = {
            let manager = Arc::clone(&manager);
            let entry = entry.clone();
            tokio::spawn(async move { manager.replay_ha_entries("docs", &[entry]).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let waited = !replay.is_finished();
        assert!(manager.get_document("docs", "one").unwrap().is_none());
        drop(pause);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), replay)
            .await
            .unwrap()
            .unwrap();
        assert!(
            waited,
            "HA replay must wait for temporary pre-admission pressure: {result:?}"
        );
        result.unwrap();
        manager.replay_ha_entries("docs", &[entry]).await.unwrap();
        assert_eq!(
            manager
                .get_existing_oplog("docs")
                .unwrap()
                .unwrap()
                .current_seq(),
            1
        );
        assert_eq!(
            manager
                .get_document("docs", "one")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "replayed"
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn slice2_replay_skips_committed_prefix_after_mid_object_restart() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let first = OpLogEntry {
            seq: 1,
            timestamp_ms: 1000,
            node_id: "original-writer".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: serde_json::json!({"objectID":"same","body":{"_id":"same","marker":"first"}}),
        };
        let mut second = first.clone();
        second.seq = 2;
        second.timestamp_ms = 1001;
        second.payload["body"]["marker"] = serde_json::json!("second");
        // A crash can leave the first task committed before the whole object's
        // cursor was saved. Reopening must finish that same object, not renumber it.
        manager
            .replay_ha_entries("docs", std::slice::from_ref(&first))
            .await
            .unwrap();
        manager
            .replay_ha_entries("docs", &[first, second])
            .await
            .unwrap();
        let sequence = manager
            .get_existing_oplog("docs")
            .unwrap()
            .unwrap()
            .current_seq();
        let document = manager.get_document("docs", "same").unwrap().unwrap();
        manager.graceful_shutdown().await;
        assert_eq!(sequence, 2, "a committed prefix was applied a second time");
        assert_eq!(document.to_json()["marker"], "second");
    }
}

/// A request's deletes, then saves, then partial updates: the order the write
/// thread applies them in.
fn document_change_actions(
    deletes: Vec<String>,
    docs: Vec<Document>,
    patches: Vec<crate::index::partial_update::RecordPatches>,
) -> Vec<WriteAction> {
    let deletes = deletes.into_iter().map(WriteAction::Delete);
    let saves = docs.into_iter().map(WriteAction::Upsert);
    let patches = patches.into_iter().map(WriteAction::PartialUpdate);
    deletes.chain(saves).chain(patches).collect()
}
