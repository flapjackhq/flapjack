//! HA client-task ownership and the replay allocator floor.
use super::*;

impl IndexManager {
    pub fn raise_ha_task_floor(&self, observed: i64) -> Result<()> {
        let next = observed
            .checked_add(1)
            .ok_or(FlapjackError::WriteAckTimeout)?;
        self.next_task_numeric_id
            .fetch_max(next.max(current_epoch_millis()), AtomicOrdering::AcqRel);
        Ok(())
    }

    pub fn ha_task_number_floor(&self) -> i64 {
        self.next_task_numeric_id
            .load(AtomicOrdering::Acquire)
            .saturating_sub(1)
    }

    pub(crate) fn register_ha_replayed_task(
        &self,
        tenant: &str,
        number: i64,
        sequence: u64,
        generation: uuid::Uuid,
    ) {
        let mut task = TaskInfo::new(format!("task_{tenant}_{number}"), number, 1);
        task.status = TaskStatus::Succeeded;
        task.indexed_documents = 1;
        // A complete source frame, rather than one source row, is this task's
        // unit of evidence. Never install the bare-number alias during replay.
        task.committed_oplog_seqs = Some(Arc::from([sequence]));
        task.ha_registration_generation = Some(generation);
        self.task_retention
            .insert_replayed(&self.tasks, tenant, task, MAX_TASKS_PER_TENANT);
    }

    /// One nonblocking lookup, with neither numeric aliases nor settings-file
    /// fallback. Drop the task shard before checking registration ownership.
    pub(crate) fn try_resident_ha_task(&self, tenant: &str, number: &str) -> Option<TaskInfo> {
        let id = format!("task_{tenant}_{number}");
        let dashmap::try_result::TryResult::Present(task) = self.tasks.try_get(&id) else {
            return None;
        };
        (task.id == id
            && task.index_name() == Some(tenant)
            && task.numeric_id > 0
            && task.numeric_id.to_string() == number
            && task.status == TaskStatus::Succeeded
            && task.rejected_count == 0
            && task.rejected_documents.is_empty())
        .then(|| task.value().clone())
    }

    /// A numeric fallback is allowed only for a task this engine issued to a
    /// client, under exactly this index. Internal replay/settings tasks are private.
    pub fn ha_client_task(&self, tenant: Option<&str>, id: &str) -> Result<TaskInfo> {
        let found = tenant
            .and_then(|tenant| {
                id.parse::<i64>()
                    .ok()
                    .and_then(|number| self.get_task(&format!("task_{tenant}_{number}")).ok())
            })
            .or_else(|| self.get_task(id).ok())
            .ok_or_else(|| FlapjackError::TaskNotFound(id.into()))?;
        let (_, suffix) = found
            .id
            .strip_prefix("task_")
            .and_then(|id| id.rsplit_once('_'))
            .ok_or_else(|| FlapjackError::TaskNotFound(id.into()))?;
        if tenant.is_some_and(|tenant| !found.owns_index(tenant))
            || suffix.starts_with("ha-internal-")
            || found.ha_registration_generation.is_none()
        {
            return Err(FlapjackError::TaskNotFound(id.into()));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slice4_a5_allocator_handles_both_private_counter_positions() {
        // An unlogged task issued by a dead process is deliberately absent from
        // replay. Exercise the private counter on either side of its number,
        // before applying the same floor rule used by writer activation/replay.
        let unlogged = current_epoch_millis() - 10;
        for initial in [unlogged - 1_000, unlogged + 1_000] {
            let root = tempfile::tempdir().unwrap();
            let manager = IndexManager::new(root.path());
            manager
                .next_task_numeric_id
                .store(initial, AtomicOrdering::Release);
            assert_eq!(
                manager.next_task_numeric_id.load(AtomicOrdering::Acquire),
                initial
            );
            manager.raise_ha_task_floor(unlogged - 2_000).unwrap();
            let admitted_at = current_epoch_millis();
            manager.raise_ha_task_floor(0).unwrap();
            let number = manager.next_numeric_task_id("docs");
            assert!(number > unlogged);
            assert!(number >= admitted_at);
            let mut written = TaskInfo::new(format!("task_docs_{number}"), number, 1);
            written.status = TaskStatus::Succeeded;
            written.ha_registration_generation = Some(uuid::Uuid::new_v4());
            manager
                .task_retention
                .insert(&manager.tasks, "docs", written, MAX_TASKS_PER_TENANT);
            assert!(manager
                .ha_client_task(Some("docs"), &unlogged.to_string())
                .is_err());
            assert_eq!(
                manager
                    .ha_client_task(Some("docs"), &number.to_string())
                    .unwrap()
                    .numeric_id,
                number
            );
        }
    }
}
