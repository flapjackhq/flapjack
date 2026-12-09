//! Shared numeric task allocation and no-op publication.
use super::*;

/// The engine's numeric task id counter, plus the index names whose stored
/// client task numbers it has already been raised above in this process.
pub(super) struct TaskNumbers {
    next: AtomicI64,
    floored: dashmap::DashSet<String>,
}

impl TaskNumbers {
    pub(super) fn new(start: i64) -> Self {
        Self {
            next: AtomicI64::new(start),
            floored: dashmap::DashSet::new(),
        }
    }
}

impl std::ops::Deref for TaskNumbers {
    type Target = AtomicI64;

    fn deref(&self) -> &AtomicI64 {
        &self.next
    }
}

impl IndexManager {
    /// Allocate a process-unique numeric task ID seeded from current epoch millis.
    /// The atomic allocator prevents simultaneous requests from reserving the
    /// same alias before either one publishes its task record.
    pub(super) fn next_numeric_task_id(&self, index: &str) -> i64 {
        self.raise_task_floor_for_index(index);
        self.next_numeric_task_id_after_floor()
    }

    /// For a caller that raised the index's floor before taking a lock the
    /// floor read must not run under (the engine-wide move mutex).
    pub(super) fn next_numeric_task_id_after_floor(&self) -> i64 {
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            self.next_task_numeric_id
                .fetch_max(current_epoch_millis(), AtomicOrdering::Relaxed);
        }
        loop {
            let numeric_id = self
                .next_task_numeric_id
                .fetch_add(1, AtomicOrdering::Relaxed);
            if !self.tasks.contains_key(&numeric_id.to_string()) {
                return numeric_id;
            }
        }
    }

    /// Reserve the real task identity before an atomic publication journal is
    /// committed. Numeric gaps on failed publication are safe; fabricated or
    /// post-commit identities are not.
    pub(crate) fn reserve_noop_task(&self, index_name: &str) -> Result<TaskInfo> {
        validate_index_name(index_name)?;
        let numeric_id = self.next_numeric_task_id(index_name);
        let task_id = format!("task_{}_{}", index_name, uuid::Uuid::new_v4());
        let mut task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        #[cfg(feature = "s3-snapshots")]
        if let Some(log) = self.ha_log() {
            task.ha_registration_generation = Some(log.admission_generation(index_name)?);
            task.ha_noop_source_seq = Some(
                self.get_existing_oplog(index_name)?
                    .map(|oplog| oplog.current_seq())
                    .unwrap_or(0),
            );
            // A no-op has no rows to confirm. It is published only on this
            // issuing generation; there is nothing for a new engine to replay.
            task.committed_oplog_seqs = Some(Arc::from([]));
        }
        task.status = TaskStatus::Succeeded;
        Ok(task)
    }

    /// Empty document writes still settle the issuing HA writer's complete
    /// accepted view and authority before HTTP may return success.
    pub async fn make_noop_task_durable(&self, index_name: &str) -> Result<TaskInfo> {
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            let task = self
                .admit_ha_document_actions(index_name, Vec::new())
                .await?;
            self.wait_for_write_durable(&task.id).await?;
            return Ok(task);
        }
        self.make_noop_task(index_name)
    }

    /// Publish a synchronous operation with both endpoints in its task record.
    pub(super) fn make_operation_task(&self, source: &str, destination: &str) -> Result<TaskInfo> {
        validate_index_name(source)?;
        let mut task = self.reserve_noop_task(destination)?;
        task.set_operation_indexes(source, destination);
        Ok(self.commit_reserved_noop_task(destination, task))
    }

    pub(crate) fn commit_reserved_noop_task(&self, index_name: &str, task: TaskInfo) -> TaskInfo {
        // Synchronous metadata operations still publish ordinary task IDs, so
        // they must pass through the same retention owner as queued writes.
        self.task_retention
            .insert(&self.tasks, index_name, task.clone(), MAX_TASKS_PER_TENANT);
        // A move or copy answering for an absent name lists its task there.
        self.retire_tasks_of_absent_index(index_name);
        task
    }

    /// The counter restarts at the clock, and an earlier run that issued more
    /// than one id per millisecond ran ahead of it. Before this process issues
    /// an index its first id, raise the counter above every number that index's
    /// `client_tasks` table holds, so no stored number is issued again to that
    /// index (it would read `published` without having run). Once per name per
    /// process; later ids pay one set lookup. A missing table gives no floor.
    /// A busy or failing store delays the id at most `CLIENT_TASK_FLOOR_BUSY`,
    /// issues it without a floor, and leaves the next id to read again. HA
    /// writes no rows yet.
    pub(super) fn raise_task_floor_for_index(&self, index: &str) {
        let numbers = &self.next_task_numeric_id;
        if numbers.floored.contains(index) || validate_index_name(index).is_err() {
            return;
        }
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            return;
        }
        // The store open runs under no engine-wide lock: two indexes' first
        // ids never wait on each other. A racing first id opens it twice.
        use crate::index::version_store::{ClientTaskFloor, VersionStore};
        match VersionStore::max_client_task(&self.base_path.join(index)) {
            ClientTaskFloor::Read(highest) => {
                if let Some(highest) = highest {
                    numbers.fetch_max(highest.saturating_add(1), AtomicOrdering::AcqRel);
                }
                numbers.floored.insert(index.to_owned());
            }
            ClientTaskFloor::Retry => {}
        }
    }

    /// A deleted or moved-away name may come back holding another table.
    pub(super) fn forget_task_floor(&self, index: &str) {
        self.next_task_numeric_id.floored.remove(index);
    }

    /// Keep `keep` client task rows for this index name and trim every `every`
    /// inserts, until the guard drops. Process-wide per name.
    #[cfg(feature = "fault-injection")]
    pub fn set_client_task_bound_for_test(
        &self,
        index: &str,
        keep: usize,
        every: usize,
    ) -> impl Drop {
        crate::index::write_queue::set_client_task_bound_for_test(index, keep, every)
    }

    /// Fail this index's next commit inside the version transaction that
    /// carries its client task rows, after the Tantivy commit.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_client_task_transaction_for_test(&self, index: &str) -> impl Drop {
        crate::index::write_queue::fail_next_finalization_for_test(
            index,
            crate::index::write_queue::FinalizationFaultPoint::AfterFirstVersionReceiptStatement,
        )
    }
}
