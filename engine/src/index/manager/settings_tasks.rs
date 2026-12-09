//! Background settings admission uses the existing task and publication owners.
use super::*;
use serde::{Deserialize, Serialize};

/// Replayable settings intent, retained by the existing background task owner.
/// Only topology changes needing an on-disk copy opt into this checkpoint.
#[derive(Clone, Serialize, Deserialize)]
pub struct SettingsTaskRecord {
    version: u8,
    pub task: TaskInfo,
    pub tenant: String,
    pub intent: serde_json::Value,
    publications: Vec<(
        publication::PublicationTarget,
        publication::PublicationTransactionId,
    )>,
}

impl SettingsTaskRecord {
    pub(crate) fn path(&self, base: &Path) -> PathBuf {
        base.join(".settings_tasks")
            .join(format!("{}.json", self.task.numeric_id))
    }

    pub(crate) fn save(&self, base: &Path) -> Result<()> {
        let root = base.join(".settings_tasks");
        crate::index::utils::ensure_private_directory(&root)?;
        let path = self.path(base);
        crate::index::atomic_write_file(&path, &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub(crate) fn read(path: &Path) -> Result<Self> {
        if !std::fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(FlapjackError::Io(
                "invalid settings task checkpoint file".into(),
            ));
        }
        let mut record: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        validate_index_name(&record.tenant)?;
        if record.version != 1
            || record.task.numeric_id < 0
            || !record.task.id.starts_with("task_")
            || record.task.index_name() != Some(record.tenant.as_str())
            || path.file_name()
                != Some(std::ffi::OsStr::new(&format!(
                    "{}.json",
                    record.task.numeric_id
                )))
        {
            return Err(FlapjackError::Io("invalid durable settings task".into()));
        }
        for (target, transaction) in &record.publications {
            publication::PublicationTarget::new(target.as_str())?;
            publication::PublicationTransactionId::new(transaction.as_str())?;
        }
        record.restore_operation_indexes()?;
        Ok(record)
    }

    fn restore_operation_indexes(&mut self) -> Result<()> {
        if self.intent["operation"] == "move" {
            let source = self.intent["source"]
                .as_str()
                .filter(|name| *name == self.tenant)
                .ok_or_else(|| FlapjackError::Io("invalid durable move owner".into()))?;
            let destination = self.intent["destination"]
                .as_str()
                .ok_or_else(|| FlapjackError::Io("invalid durable move destination".into()))?;
            validate_index_name(source)?;
            validate_index_name(destination)?;
            self.task.set_operation_indexes(source, destination);
        }
        Ok(())
    }

    pub(crate) fn checkpoint_status(path: &Path, status: TaskStatus) -> Result<TaskInfo> {
        let mut record = Self::read(path)?;
        record.task.status = status;
        let base = path
            .ancestors()
            .nth(2)
            .ok_or_else(|| FlapjackError::Io("settings task path has no data root".into()))?;
        record.cleanup_staging(base)?;
        // Keep status, not copies of settings or records, after completion. A
        // move keeps its names and request id (repeats and the 24-hour
        // retention read them) plus when it finished.
        record.intent = if record.intent["operation"] == "move" {
            serde_json::json!({
                "operation": "move",
                "source": record.intent["source"],
                "destination": record.intent["destination"],
                "requestId": record.intent["requestId"],
                "linkAuthorizedNames": record.intent.get("linkAuthorizedNames").cloned().unwrap_or_else(|| serde_json::json!([])),
                "finishedAtMs": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as u64),
            })
        } else {
            serde_json::Value::Null
        };
        record.publications.clear();
        record.save(base)?;
        if let Err(error) = record.trim_terminal_records(base) {
            tracing::warn!(%error, "settings task retention cleanup failed");
        }
        Ok(record.task)
    }

    fn cleanup_staging(&mut self, base: &Path) -> Result<()> {
        let mut retained = Vec::new();
        let is_move = self.intent["operation"] == "move";
        for (target, transaction) in &self.publications {
            let paths = publication::PublicationPaths::new(base, target, transaction);
            if !paths.journal.try_exists()? {
                if is_move && (!paths.staging.is_dir() || paths.backup.try_exists()?) {
                    // A missing journal is not proof that activation never ran.
                    // Only an intact, unpromoted staging tree with no backup can
                    // be aborted here. Leave uncertain evidence to the scanner.
                    retained.push((target.clone(), transaction.clone()));
                    continue;
                }
                publication::abort_unjournaled_publication(base, target.clone(), transaction)?;
                if is_move {
                    // Startup proved there was no activation. A replay may
                    // stage again; it must not keep a dangling transaction.
                    continue;
                }
            }
            retained.push((target.clone(), transaction.clone()));
        }
        self.publications = retained;
        let work = base
            .join(".settings_tasks")
            .join(format!("work-{}", self.task.numeric_id));
        if work.exists() {
            crate::index::utils::ensure_private_directory(&work)?;
            std::fs::remove_dir_all(work)?;
        }
        Ok(())
    }

    pub(crate) fn publication_journals_for_target(
        &self,
        base: &Path,
        expected: &str,
    ) -> Result<Vec<publication::PublicationJournal>> {
        self.publications
            .iter()
            .map(|(target, transaction)| {
                if target.as_str() != expected {
                    return Err(FlapjackError::Io("move publication target mismatch".into()));
                }
                publication::read_bound_publication_journal(base, target, transaction)
            })
            .collect()
    }

    fn trim_terminal_records(&self, base: &Path) -> Result<()> {
        let mut terminal = Vec::new();
        for entry in std::fs::read_dir(base.join(".settings_tasks"))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let record = Self::read(&path)?;
            if record.tenant == self.tenant && IndexManager::is_task_terminal(&record.task.status) {
                terminal.push((record.task.numeric_id, entry.path()));
            }
        }
        terminal.sort_by_key(|(id, _)| *id);
        let excess = terminal.len().saturating_sub(MAX_TASKS_PER_TENANT);
        for (_, path) in terminal.into_iter().take(excess) {
            crate::index::utils::durable_remove_file(&path)?;
        }
        Ok(())
    }

    /// Record that a pending move's activation committed (see pending_move.rs).
    pub(crate) fn mark_move_committed(base: &Path, numeric_id: i64) -> Result<()> {
        let path = base
            .join(".settings_tasks")
            .join(format!("{numeric_id}.json"));
        let mut record = Self::read(&path)?;
        record.intent["committed"] = serde_json::Value::Bool(true);
        record.save(base)
    }

    pub(crate) fn add_publication(
        base: &Path,
        numeric_id: i64,
        target: publication::PublicationTarget,
        transaction: publication::PublicationTransactionId,
    ) -> Result<()> {
        let path = base
            .join(".settings_tasks")
            .join(format!("{numeric_id}.json"));
        let mut record = Self::read(&path)?;
        record.publications.push((target, transaction));
        record.save(base)
    }
}

impl IndexManager {
    /// Reserve the bounded queue slot before durably accepting a replayable
    /// settings request. The callback receives the same ID returned over HTTP.
    pub fn enqueue_recoverable_settings_operation<F, Fut>(
        &self,
        tenant: &str,
        intent: serde_json::Value,
        operation: F,
    ) -> Result<TaskInfo>
    where
        F: FnOnce(i64) -> Fut,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        validate_index_name(tenant)?;
        std::fs::create_dir_all(&self.base_path)?;
        let task = TaskInfo::new(
            format!("task_{}_{}", tenant, uuid::Uuid::new_v4()),
            self.next_numeric_task_id(tenant),
            0,
        );
        let record = SettingsTaskRecord {
            version: 1,
            task: task.clone(),
            tenant: tenant.into(),
            intent,
            publications: Vec::new(),
        };
        self.task_queue.enqueue_recoverable_operation(
            record,
            &self.base_path,
            operation(task.numeric_id),
        )?;
        Ok(task)
    }

    /// Durably accept replayable work that runs outside the settings queue
    /// (a pending move). The record is the same one startup replays. The
    /// caller raises the index's id floor first, outside its own locks.
    pub fn accept_recoverable_task(
        &self,
        tenant: &str,
        intent: serde_json::Value,
    ) -> Result<SettingsTaskRecord> {
        validate_index_name(tenant)?;
        std::fs::create_dir_all(&self.base_path)?;
        let mut record = SettingsTaskRecord {
            version: 1,
            task: TaskInfo::new(
                format!("task_{}_{}", tenant, uuid::Uuid::new_v4()),
                self.next_numeric_task_id_after_floor(),
                0,
            ),
            tenant: tenant.into(),
            intent,
            publications: Vec::new(),
        };
        record.restore_operation_indexes()?;
        record.save(&self.base_path)?;
        // A new task is listed under its name even before the index exists:
        // the operation it queues may be the one that creates it.
        self.task_retention.insert(
            &self.tasks,
            tenant,
            record.task.clone(),
            MAX_TASKS_PER_TENANT,
        );
        Ok(record)
    }

    /// Remove only task-owned, unjournaled staging before the canonical
    /// publication scanner runs. Journaled transactions belong to that scanner.
    pub fn prepare_settings_task_recovery(&self) -> Result<Vec<SettingsTaskRecord>> {
        let mut records = self.settings_task_records()?;
        for record in &mut records {
            let previous = record.publications.len();
            record.cleanup_staging(&self.base_path)?;
            if record.publications.len() != previous {
                record.save(&self.base_path)?;
            }
        }
        Ok(records)
    }

    /// Inspect accepted settings work without replaying it or removing staging.
    /// Startup policy must check these intents before enabling another mode.
    pub fn settings_task_records(&self) -> Result<Vec<SettingsTaskRecord>> {
        let root = self.base_path.join(".settings_tasks");
        if !root.exists() {
            return Ok(Vec::new());
        }
        crate::index::utils::ensure_private_directory(&root)?;
        let mut records = Vec::new();
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            if crate::index::utils::is_temporary_entry(&entry.path()) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let id = name
                    .strip_prefix("work-")
                    .and_then(|id| id.parse::<i64>().ok())
                    .ok_or_else(|| FlapjackError::Io("invalid settings work directory".into()))?;
                if !root.join(format!("{id}.json")).is_file() {
                    return Err(FlapjackError::Io(
                        "settings work has no durable intent".into(),
                    ));
                }
                continue;
            }
            let record = SettingsTaskRecord::read(&entry.path())?;
            records.push(record);
        }
        records.sort_by_key(|record| record.task.numeric_id);
        Ok(records)
    }

    /// Every saved record that can be read; the rest are logged and skipped.
    /// For a start under the release write fence, which only reads them.
    pub fn readable_settings_task_records(&self) -> Vec<SettingsTaskRecord> {
        let entries = match std::fs::read_dir(self.base_path.join(".settings_tasks")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "settings task records unreadable");
                return Vec::new();
            }
        };
        let mut records = Vec::new();
        for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
            if path.extension().is_none_or(|extension| extension != "json") || !path.is_file() {
                continue;
            }
            match SettingsTaskRecord::read(&path) {
                Ok(record) => records.push(record),
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "skipping unreadable settings task record")
                }
            }
        }
        records.sort_by_key(|record| record.task.numeric_id);
        records
    }

    /// Raise the task counter above every saved record id. The counter starts
    /// at the clock, so after a busy earlier run or a clock step back it could
    /// hand out a saved record's number again. Ids come from the file names
    /// (`<id>.json`), so a record that cannot be read still counts.
    pub fn raise_task_ids_above_saved_records(&self) {
        let Ok(entries) = std::fs::read_dir(self.base_path.join(".settings_tasks")) else {
            return;
        };
        let highest = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                name.to_str()?.strip_suffix(".json")?.parse::<i64>().ok()
            })
            .max();
        if let Some(highest) = highest {
            self.next_task_numeric_id
                .fetch_max(highest.saturating_add(1), AtomicOrdering::AcqRel);
        }
    }

    /// The task a saved record holds, for a numeric id that in-memory task
    /// retention no longer has (a moved-away temp index's move task leaves
    /// memory once the engine-wide retired list passes its bound).
    pub(crate) fn saved_settings_task(&self, task_id: &str) -> Option<TaskInfo> {
        let id = task_id.parse::<i64>().ok().filter(|id| *id >= 0)?;
        let path = self
            .base_path
            .join(".settings_tasks")
            .join(format!("{id}.json"));
        SettingsTaskRecord::read(&path)
            .ok()
            .map(|record| record.task)
    }

    /// Restore the task's canonical and numeric aliases, including its original
    /// pending state, before replay or after the durable completion checkpoint.
    pub fn restore_settings_task(&self, record: &SettingsTaskRecord) {
        self.task_retention.insert(
            &self.tasks,
            &record.tenant,
            record.task.clone(),
            MAX_TASKS_PER_TENANT,
        );
        self.retire_tasks_of_absent_index(&record.tenant);
    }

    /// A name with no index folder (a finished move's temp source, an absent
    /// move source) keeps no task list: its tasks go to the bounded retired
    /// list instead of a list only a later DELETE of the name would remove.
    pub(super) fn retire_tasks_of_absent_index(&self, name: &str) {
        // Absent only once no rename of it is running: a MOVE's gap between
        // its two renames is not a deleted index (as `delete_tenant_inner`).
        let path = self.base_path.join(name);
        if !path.exists() && !publication::live_folder_after_renames(&path) {
            self.task_retention.retire_index(&self.tasks, name);
        }
    }

    pub fn finish_recovered_settings_task(
        &self,
        record: &SettingsTaskRecord,
        status: TaskStatus,
    ) -> Result<()> {
        let task = SettingsTaskRecord::checkpoint_status(&record.path(&self.base_path), status)?;
        self.task_retention
            .insert(&self.tasks, &record.tenant, task, MAX_TASKS_PER_TENANT);
        self.retire_tasks_of_absent_index(&record.tenant);
        Ok(())
    }
    /// Use the existing bounded background owner and ordinary task retention.
    pub fn enqueue_index_operation(
        &self,
        tenant: &str,
        operation: impl std::future::Future<Output = Result<()>> + Send + 'static,
    ) -> Result<TaskInfo> {
        validate_index_name(tenant)?;
        let task = TaskInfo::new(
            format!("task_{}_{}", tenant, uuid::Uuid::new_v4()),
            self.next_numeric_task_id(tenant),
            0,
        );
        self.task_queue
            .enqueue_operation(task.clone(), tenant, operation)?;
        Ok(task)
    }

    pub fn observe_index_epoch(&self, tenant: &str) -> Result<publication::PublicationEpoch> {
        let target = publication::PublicationTarget::new(tenant)?;
        publication::capture_publication_epoch(&self.base_path, &target)
            .map_err(|error| Self::admission_epoch_error(tenant, error))
    }

    pub fn guard_index_epoch(
        &self,
        tenant: &str,
        epoch: publication::PublicationEpoch,
    ) -> Result<publication::PublicationEpochAdmissionGuard> {
        let target = publication::PublicationTarget::new(tenant)?;
        publication::try_validate_publication_epoch_admission(&self.base_path, &target, epoch)
            .map_err(|error| Self::admission_epoch_error(tenant, error))
    }
    pub fn make_noop_task(&self, index_name: &str) -> Result<TaskInfo> {
        let task = self.reserve_noop_task(index_name)?;
        Ok(self.commit_reserved_noop_task(index_name, task))
    }
}
