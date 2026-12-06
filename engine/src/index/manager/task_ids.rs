//! Shared numeric task allocation and no-op publication.
use super::*;

impl IndexManager {
    /// Allocate a process-unique numeric task ID seeded from current epoch millis.
    /// The atomic allocator prevents simultaneous requests from reserving the
    /// same alias before either one publishes its task record.
    pub(super) fn next_numeric_task_id(&self) -> i64 {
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
        let numeric_id = self.next_numeric_task_id();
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
        let task = self.make_noop_task(index_name)?;
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            self.wait_for_write_durable(&task.id).await?;
        }
        Ok(task)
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
}
