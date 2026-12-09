use crate::types::{TaskInfo, TaskStatus};
use dashmap::DashMap;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Tasks of deleted or moved-away indexes kept readable, engine-wide. A stock
/// client waits on the delete task, or on the MOVE task under the removed temp
/// name, right after the index is gone; every replaceAllObjects removes a
/// uniquely named temp index, so these must share one bound, not one per name.
pub(crate) const MAX_RETIRED_TASKS: usize = 10_000;

/// Finished tasks of one index handed to the retired list when it retires;
/// older finished ones leave memory then. A client polls only an index's last
/// tasks once it is gone (the DELETE, the MOVE under a temp name, the final
/// batches), and a temp index of a large replaceAllObjects holds up to 1,000
/// batch ids nobody polls: at 100 per index the retired list holds about 100
/// retirements, not 10, before a finished DELETE task can be pushed out.
pub(crate) const RETIRED_FINISHED_PER_INDEX: usize = 100;

/// Task ids in admission order. Membership keeps a status refresh of a listed
/// task (admission, then completion) from counting it twice.
#[derive(Default)]
struct TaskList {
    order: VecDeque<String>,
    members: HashSet<String>,
}

impl TaskList {
    fn push(&mut self, id: &str) {
        if self.members.insert(id.to_owned()) {
            self.order.push_back(id.to_owned());
        }
    }

    /// Drop the oldest finished tasks, with their numeric aliases, until
    /// `len + reserved <= max`. In-flight tasks stay visible for wait loops: with
    /// too few finished tasks the list stays over `max` until a later call.
    fn evict(
        &mut self,
        tasks: &DashMap<String, TaskInfo>,
        max: usize,
        reserved: usize,
        protected: Option<&str>,
    ) {
        let mut position = 0;
        while self.order.len() + reserved > max && position < self.order.len() {
            let removable = {
                let id = self.order[position].as_str();
                Some(id) != protected
                    && tasks.get(id).is_none_or(|task| {
                        !matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing)
                    })
            };
            if !removable {
                position += 1;
                continue;
            }
            let Some(id) = self.order.remove(position) else {
                break;
            };
            self.members.remove(&id);
            drop_task(tasks, &id);
        }
    }
}

fn drop_task(tasks: &DashMap<String, TaskInfo>, id: &str) {
    if let Some((_, task)) = tasks.remove(id) {
        // Another task's alias may hold this number (HA replay registers
        // canonical ids only); remove the alias only when it is ours.
        tasks.remove_if(&task.numeric_id.to_string(), |_, alias| alias.id == id);
    }
}

#[derive(Default)]
struct IndexTasks {
    list: TaskList,
    /// Set once the index is deleted or moved away and its ids handed to the
    /// retired list; a holder of this list must then look the name up again.
    retired: bool,
}

/// Owns which tasks stay in the shared task map. Each index name has its own
/// list behind its own lock, so an insert never walks the shared map and two
/// indexes never share a lock or count each other's tasks (exact names:
/// index `a` does not own `a_b`'s tasks).
///
/// Lock order: the retired lock, then a name's lock, then task-map shards.
/// Only `retire_index` holds the retired lock and a name's lock together; no
/// path takes a name's lock and then the retired lock.
#[derive(Default)]
pub(crate) struct TaskRetention {
    indexes: DashMap<String, Arc<Mutex<IndexTasks>>>,
    /// Taken only when an index is retired and for refreshes of its tasks.
    retired: Mutex<TaskList>,
    #[cfg(test)]
    before_list_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_retire_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn publish(tasks: &DashMap<String, TaskInfo>, task: TaskInfo, with_alias: bool) {
    if with_alias {
        tasks.insert(task.id.clone(), task.clone());
        tasks.insert(task.numeric_id.to_string(), task);
    } else {
        tasks.insert(task.id.clone(), task);
    }
}

impl TaskRetention {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant_id: &str,
        task: TaskInfo,
        max_tasks: usize,
    ) {
        self.insert_listed(tasks, tenant_id, task, max_tasks, true, false);
    }

    /// A waiter's status refresh of a task it read earlier. Publishes only
    /// while the task is still listed: a task dropped since (evicted, or one
    /// of the older finished tasks a retirement lets go) stays gone, instead
    /// of coming back in a list for a name that may no longer exist.
    pub(crate) fn refresh(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        index: &str,
        task: TaskInfo,
        max_tasks: usize,
    ) {
        self.insert_listed(tasks, index, task, max_tasks, true, true);
    }

    /// HA replay registers the canonical id only, never the bare-number alias.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn insert_replayed(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant: &str,
        task: TaskInfo,
        max_tasks: usize,
    ) {
        self.insert_listed(tasks, tenant, task, max_tasks, false, false);
    }

    fn insert_listed(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        index: &str,
        task: TaskInfo,
        max_tasks: usize,
        with_alias: bool,
        listed_only: bool,
    ) {
        // Already published: this is a status refresh. If the live list does
        // not hold it, it may belong to a retired incarnation of this name.
        let refresh = tasks.contains_key(&task.id);
        if listed_only && !refresh {
            return;
        }
        loop {
            let existing = self
                .indexes
                .get(index)
                .map(|entry| Arc::clone(entry.value()));
            let unlisted = refresh
                && existing.as_ref().is_none_or(|list| {
                    let list = lock(list);
                    list.retired || !list.list.members.contains(&task.id)
                });
            if unlisted && (self.refresh_retired(tasks, &task, with_alias) || listed_only) {
                return;
            }
            let list = existing.unwrap_or_else(|| {
                Arc::clone(self.indexes.entry(index.to_owned()).or_default().value())
            });
            #[cfg(test)]
            if let Some(hook) = lock(&self.before_list_lock).take() {
                hook();
            }
            let mut list = lock(&list);
            // Retired since it was looked up: its ids went to the retired list
            // and nothing evicts from it again. Look the name up afresh.
            if list.retired {
                continue;
            }
            if listed_only && !list.list.members.contains(&task.id) {
                return;
            }
            // Refresh in place so readers never lose an already-published task;
            // a new task reserves its slot and is protected like a refresh.
            let reserved = usize::from(!list.list.members.contains(&task.id));
            list.list
                .evict(tasks, max_tasks, reserved, Some(task.id.as_str()));
            list.list.push(&task.id);
            publish(tasks, task, with_alias);
            return;
        }
    }

    fn refresh_retired(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        task: &TaskInfo,
        with_alias: bool,
    ) -> bool {
        let mut retired = lock(&self.retired);
        if !retired.members.contains(&task.id) {
            return false;
        }
        publish(tasks, task.clone(), with_alias);
        retired.evict(tasks, MAX_RETIRED_TASKS, 0, Some(task.id.as_str()));
        true
    }

    pub(crate) fn trim(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant_id: &str,
        max_tasks: usize,
    ) {
        let Some(list) = self
            .indexes
            .get(tenant_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return;
        };
        let mut list = lock(&list);
        if !list.retired {
            list.list.evict(tasks, max_tasks, 0, None);
        }
    }

    /// The index was deleted or moved away (or never had a folder): hand its
    /// in-flight tasks and its newest [`RETIRED_FINISHED_PER_INDEX`] finished
    /// ones to the engine-wide retired list (oldest finished dropped first past
    /// [`MAX_RETIRED_TASKS`]); its older finished tasks leave memory now. A
    /// re-created index of this name starts a new list.
    pub(crate) fn retire_index(&self, tasks: &DashMap<String, TaskInfo>, index: &str) {
        // Held from before the name's list is removed until its ids are in:
        // a completion that misses the live list waits here and then finds its
        // id, instead of starting a list for the name that nothing trims.
        let mut retired = lock(&self.retired);
        let Some((_, list)) = self.indexes.remove(index) else {
            return;
        };
        #[cfg(test)]
        if let Some(hook) = lock(&self.after_retire_lookup).take() {
            hook();
        }
        let mut list = lock(&list);
        list.retired = true;
        let mut finished = 0;
        let mut handed = Vec::new();
        for id in std::mem::take(&mut list.list.order).into_iter().rev() {
            let in_flight = tasks
                .get(&id)
                .map(|task| matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing));
            match in_flight {
                None => {}
                Some(true) => handed.push(id),
                Some(false) if finished < RETIRED_FINISHED_PER_INDEX => {
                    finished += 1;
                    handed.push(id);
                }
                Some(false) => drop_task(tasks, &id),
            }
        }
        for id in handed.iter().rev() {
            retired.push(id);
        }
        retired.evict(tasks, MAX_RETIRED_TASKS, 0, None);
    }

    #[cfg(test)]
    fn run_after_retire_lookup(&self, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.after_retire_lookup) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_before_list_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.before_list_lock) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn live_index_count(&self) -> usize {
        self.indexes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dashmap::try_result::TryResult;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    #[test]
    fn refresh_keeps_canonical_id_visible_while_numeric_alias_is_locked() {
        let tasks = Arc::new(DashMap::new());
        let mut task = TaskInfo::new("task_visible_1".into(), 1, 1);
        // Choose separate shards, then block only the numeric-alias update.
        let numeric_guard = loop {
            tasks.insert(task.id.clone(), task.clone());
            let alias = task.numeric_id.to_string();
            tasks.insert(alias.clone(), task.clone());
            let guard = tasks.get(&alias).unwrap();
            if matches!(tasks.try_get_mut(&task.id), TryResult::Present(_)) {
                break guard;
            }
            drop(guard);
            tasks.remove(&alias);
            task.numeric_id += 1;
            assert!(task.numeric_id < 1024, "could not select distinct shards");
        };
        task.status = TaskStatus::Succeeded;
        let started = Arc::new(Barrier::new(2));
        let writer = std::thread::spawn({
            let tasks = Arc::clone(&tasks);
            let task = task.clone();
            let started = Arc::clone(&started);
            move || {
                started.wait();
                TaskRetention::new().insert(&tasks, "visible", task, 10);
            }
        });
        started.wait();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut missing = false;
        while Instant::now() < deadline {
            if tasks.get(&task.id).is_none() {
                missing = true;
                break;
            }
            std::thread::yield_now();
        }
        assert!(
            !writer.is_finished(),
            "numeric alias must still block the writer"
        );
        drop(numeric_guard);
        writer.join().unwrap();
        assert!(
            !missing,
            "a published task disappeared during status refresh"
        );
        for key in [&task.id, &task.numeric_id.to_string()] {
            assert_eq!(tasks.get(key).unwrap().status, TaskStatus::Succeeded);
        }
    }

    #[test]
    fn refresh_protects_its_task_when_inflight_tasks_exceed_capacity() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let mut first = TaskInfo::new("task_visible_1".into(), 1, 1);
        let second = TaskInfo::new("task_visible_2".into(), 2, 1);
        retention.insert(&tasks, "visible", first.clone(), 1);
        retention.insert(&tasks, "visible", second.clone(), 1);
        first.status = TaskStatus::Succeeded;
        retention.insert(&tasks, "visible", first.clone(), 1);
        for task in [first, second] {
            assert!(tasks.contains_key(&task.id));
            assert!(tasks.contains_key(&task.numeric_id.to_string()));
        }
    }
    #[test]
    fn slice4_a5_live_admission_and_trim_preserve_other_index_and_its_alias() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let generation = uuid::Uuid::new_v4();
        let mut other = TaskInfo::new("task_A_B_original".into(), 90, 1);
        other.status = TaskStatus::Succeeded;
        other.ha_registration_generation = Some(generation);
        other.created_at -= std::time::Duration::from_secs(86400);
        retention.insert(&tasks, "A_B", other.clone(), 10);
        let mut replayed = TaskInfo::new("task_A_90".into(), 90, 1);
        replayed.status = TaskStatus::Succeeded;
        replayed.ha_registration_generation = Some(generation);
        retention.insert_replayed(&tasks, "A", replayed.clone(), 1);
        let mut current = TaskInfo::new("task_A_live".into(), 91, 1);
        current.status = TaskStatus::Succeeded;
        current.ha_registration_generation = Some(generation);
        retention.insert(&tasks, "A", current.clone(), 1);
        retention.trim(&tasks, "A", 1);
        assert_eq!(tasks.get(&other.id).unwrap().id, other.id);
        assert_eq!(tasks.get("90").unwrap().id, other.id);
        assert!(tasks.get(&replayed.id).is_none());
        assert_eq!(tasks.get(&current.id).unwrap().id, current.id);
    }

    fn finished(id: &str, numeric_id: i64) -> TaskInfo {
        let mut task = TaskInfo::new(id.into(), numeric_id, 1);
        task.status = TaskStatus::Succeeded;
        task
    }

    #[test]
    fn index_does_not_count_or_evict_tasks_of_a_longer_name_sharing_its_prefix() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let mut other = finished("task_a_b_old", 1);
        other.created_at -= Duration::from_secs(86400);
        retention.insert(&tasks, "a_b", other.clone(), 2);
        let own = [finished("task_a_2", 2), finished("task_a_3", 3)];
        for task in &own {
            retention.insert(&tasks, "a", task.clone(), 2);
        }
        // Index `a` holds exactly its cap of its own tasks; `a_b` is another index.
        assert!(
            tasks.contains_key(&other.id) && tasks.contains_key("1"),
            "index `a` evicted a task of index `a_b`"
        );
        for task in &own {
            assert!(tasks.contains_key(&task.id), "{} was evicted", task.id);
        }
    }

    #[test]
    fn completion_refresh_does_not_count_a_task_twice() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let mut admitted: Vec<_> = (1..=3)
            .map(|n| TaskInfo::new(format!("task_refresh_{n}"), n, 1))
            .collect();
        for task in &admitted {
            retention.insert(&tasks, "refresh", task.clone(), 3);
        }
        // The same task is inserted again at completion (write.rs waiters).
        for task in &mut admitted {
            task.status = TaskStatus::Succeeded;
            retention.insert(&tasks, "refresh", task.clone(), 3);
        }
        for task in &admitted {
            assert!(
                tasks.contains_key(&task.id),
                "{} evicted under the cap",
                task.id
            );
        }
        retention.insert(&tasks, "refresh", finished("task_refresh_4", 4), 3);
        assert!(!tasks.contains_key("task_refresh_1") && !tasks.contains_key("1"));
        for id in ["task_refresh_2", "task_refresh_3", "task_refresh_4"] {
            assert!(
                tasks.contains_key(id),
                "{id} evicted; only the oldest may go"
            );
        }
    }

    fn listed_task_count(manager: &crate::IndexManager, index: &str) -> usize {
        let prefix = format!("task_{index}_");
        manager
            .tasks
            .iter()
            .filter(|entry| entry.key().starts_with(&prefix))
            .count()
    }

    #[tokio::test]
    async fn tasks_redriven_at_startup_are_held_to_the_cap_and_evicted() {
        use crate::index::manager::MAX_TASKS_PER_TENANT;
        use crate::index::write_queue::admission::{
            WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket,
        };
        let root = tempfile::tempdir().unwrap();
        let index = "redrive";
        crate::IndexManager::new(root.path())
            .create_tenant(index)
            .unwrap();
        let redriven_id = format!("task_{index}_redriven");
        WriteAdmissionStore::open(root.path(), index)
            .unwrap()
            .append_record(WriteAdmissionRecord::new(
                WriteAdmissionTicket::new(
                    index.to_string(),
                    crate::index::manager::publication::PublicationEpoch(0),
                ),
                redriven_id.clone(),
                10_001,
                1,
                vec![crate::index::write_queue::WriteAction::Upsert(
                    crate::types::Document {
                        id: "doc".into(),
                        fields: std::collections::HashMap::new(),
                    },
                )],
            ))
            .unwrap();

        let restarted = crate::IndexManager::new(root.path());
        for n in 0..MAX_TASKS_PER_TENANT as i64 {
            restarted.task_retention.insert(
                &restarted.tasks,
                index,
                finished(&format!("task_{index}_before_{n}"), 20_000 + n),
                MAX_TASKS_PER_TENANT,
            );
        }
        // Opening the index creates its write queue, which re-drives the record.
        restarted.get_document(index, "doc").unwrap();
        assert!(
            listed_task_count(&restarted, index) <= MAX_TASKS_PER_TENANT,
            "re-drive put {} tasks in memory for a cap of {MAX_TASKS_PER_TENANT}",
            listed_task_count(&restarted, index)
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while restarted.get_task(&redriven_id).unwrap().status != TaskStatus::Succeeded {
            assert!(Instant::now() < deadline, "re-driven task never finished");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for n in 0..MAX_TASKS_PER_TENANT as i64 {
            restarted.task_retention.insert(
                &restarted.tasks,
                index,
                finished(&format!("task_{index}_after_{n}"), 40_000 + n),
                MAX_TASKS_PER_TENANT,
            );
        }
        assert!(
            restarted.get_task(&redriven_id).is_err() && restarted.get_task("10001").is_err(),
            "a re-driven task outlived {MAX_TASKS_PER_TENANT} later tasks"
        );
        restarted.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn deleted_index_tasks_stay_readable_and_are_not_counted_by_its_new_incarnation() {
        use crate::index::manager::MAX_TASKS_PER_TENANT;
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        let index = "gone".to_string();
        manager.create_tenant(&index).unwrap();
        let old: Vec<_> = (0..MAX_TASKS_PER_TENANT as i64)
            .map(|n| finished(&format!("task_gone_old{n}"), 30_000 + n))
            .collect();
        for task in &old {
            manager.task_retention.insert(
                &manager.tasks,
                &index,
                task.clone(),
                MAX_TASKS_PER_TENANT,
            );
        }
        manager.delete_tenant(&index).await.unwrap();
        manager.create_tenant(&index).unwrap();
        for n in 0..MAX_TASKS_PER_TENANT as i64 {
            manager.task_retention.insert(
                &manager.tasks,
                &index,
                finished(&format!("task_gone_new{n}"), 40_000 + n),
                MAX_TASKS_PER_TENANT,
            );
        }
        // The deleted index's newest tasks went to the retired list: still
        // readable, and not evicted to fill the re-created index's own list.
        for task in &old[MAX_TASKS_PER_TENANT - RETIRED_FINISHED_PER_INDEX..] {
            assert!(
                manager.get_task(&task.id).is_ok()
                    && manager.get_task(&task.numeric_id.to_string()).is_ok(),
                "{} of the deleted index was dropped by its re-created namesake",
                task.id
            );
        }
        manager.graceful_shutdown().await;
    }

    #[test]
    fn tasks_of_12000_retired_indexes_stay_within_the_retired_bound() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let names: usize = 12_000;
        for n in 0..names {
            let index = format!("tmp{n}");
            retention.insert(
                &tasks,
                &index,
                finished(&format!("task_{index}_write"), 2 * n as i64),
                1_000,
            );
            // The delete or MOVE task is still running when the index leaves.
            let leaving = TaskInfo::new(format!("task_{index}_leave"), 2 * n as i64 + 1, 0);
            retention.insert(&tasks, &index, leaving.clone(), 1_000);
            retention.retire_index(&tasks, &index);
            if n % 2 == 0 {
                // A queued delete finishes in place (task_queue).
                tasks.alter(&leaving.id, |_, mut task| {
                    task.status = TaskStatus::Succeeded;
                    task
                });
            } else {
                // A MOVE finishes through retention (settings task checkpoint).
                let mut done = leaving;
                done.status = TaskStatus::Succeeded;
                retention.insert(&tasks, &index, done, 1_000);
            }
        }
        let canonical = tasks
            .iter()
            .filter(|e| e.key().starts_with("task_"))
            .count();
        assert!(
            canonical <= 10_000,
            "{canonical} tasks of retired indexes held for a bound of 10,000"
        );
        assert_eq!(
            retention.live_index_count(),
            0,
            "a completion for a retired name created a list nothing trims"
        );
        // The newest retired names still answer, as a waiting client needs.
        let last = names - 1;
        for id in [
            format!("task_tmp{last}_write"),
            format!("task_tmp{last}_leave"),
        ] {
            assert_eq!(
                tasks.get(&id).unwrap().status,
                TaskStatus::Succeeded,
                "{id}"
            );
        }
        assert!(tasks.contains_key(&(2 * last + 1).to_string()));
    }

    /// Measurement for the retention scan, not a check: run with
    /// `--ignored --nocapture`. Fills the shared task map with finished tasks of
    /// other indexes, then times single-record durable writes on one index.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn measure_single_record_write_latency_with_many_finished_tasks() {
        let other_indexes: usize = std::env::var("RETENTION_MEASURE_INDEXES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2_000);
        let per_index: usize = 1_000;
        let writes: usize = std::env::var("RETENTION_MEASURE_WRITES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(300);
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        manager.create_tenant("measured").unwrap();
        let filled = Instant::now();
        let mut numeric = 1_000_000_000_i64;
        // Steady state: the timed index is at its cap before the first timed
        // write, so every timed write also evicts one finished task.
        for n in 0..per_index {
            numeric += 1;
            manager.insert_task_for_test(finished(&format!("task_measured_{n}"), numeric));
        }
        for index in 0..other_indexes {
            for n in 0..per_index {
                numeric += 1;
                manager.insert_task_for_test(finished(&format!("task_other{index}_{n}"), numeric));
            }
        }
        let fill_secs = filled.elapsed().as_secs_f64();
        let document = |n: usize| crate::types::Document {
            id: format!("doc{n}"),
            fields: std::collections::HashMap::new(),
        };
        // Warm the writer and queue before timing.
        for n in 0..10 {
            manager
                .add_documents_durable("measured", vec![document(n)])
                .await
                .unwrap();
        }
        let mut micros = Vec::with_capacity(writes);
        for n in 0..writes {
            let started = Instant::now();
            manager
                .add_documents_durable("measured", vec![document(100 + n)])
                .await
                .unwrap();
            micros.push(started.elapsed().as_micros());
        }
        micros.sort_unstable();
        let at = |q: f64| micros[((micros.len() as f64 * q) as usize).min(micros.len() - 1)];
        println!(
            "RETENTION_MEASURE other_indexes={other_indexes} per_index={per_index} map_entries={} fill_s={fill_secs:.1} writes={writes} p50_us={} p99_us={}",
            manager.tasks.len(),
            at(0.50),
            at(0.99)
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn deletes_of_12000_absent_names_keep_no_list_and_stay_within_the_retired_bound() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        let mut last = None;
        for n in 0..12_000 {
            // The HTTP DELETE path: the task is listed under the name, then the
            // queued operation finds no index there.
            let name = format!("absent{n}");
            let worker = Arc::clone(&manager);
            let target = name.clone();
            let (done, finished) = tokio::sync::oneshot::channel();
            let task = manager
                .enqueue_index_operation(&name, async move {
                    let result = worker.delete_tenant(&target).await;
                    let _ = done.send(());
                    result.or(Ok(()))
                })
                .unwrap();
            finished.await.unwrap();
            last = Some(task.id);
        }
        let last = last.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(
            manager.get_task(&last).unwrap().status,
            TaskStatus::Enqueued | TaskStatus::Processing
        ) {
            assert!(Instant::now() < deadline, "last DELETE task never finished");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let held = manager
            .tasks
            .iter()
            .filter(|e| e.key().starts_with("task_absent"))
            .count();
        assert!(
            held <= 10_000,
            "{held} DELETE tasks of absent names held for a bound of 10,000"
        );
        assert_eq!(
            manager.task_retention.live_index_count(),
            0,
            "a DELETE of an absent name left a list for it"
        );
        manager.graceful_shutdown().await;
    }

    #[test]
    fn insert_racing_a_retirement_lists_the_task_again() {
        let tasks = Arc::new(DashMap::new());
        let retention = Arc::new(TaskRetention::new());
        retention.insert(&tasks, "race", finished("task_race_before", 1), 10);
        // The insert has looked up the name's list; the name retires before it
        // takes that list's lock (deterministic: the hook runs in between).
        retention.run_before_list_lock({
            let (tasks, retention) = (Arc::clone(&tasks), Arc::clone(&retention));
            move || retention.retire_index(&tasks, "race")
        });
        retention.insert(&tasks, "race", finished("task_race_after", 2), 10);
        assert!(tasks.contains_key("task_race_after"));
        // Listed under the name again, so the name's own trim can evict it.
        retention.trim(&tasks, "race", 0);
        assert!(
            !tasks.contains_key("task_race_after") && !tasks.contains_key("2"),
            "the insert published into a retired list nothing evicts from"
        );
        assert!(
            tasks.contains_key("task_race_before"),
            "retired task dropped"
        );
    }

    #[test]
    fn evicted_id_inserted_again_is_listed_and_evictable() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        retention.insert(&tasks, "again", finished("task_again_1", 1), 1);
        retention.insert(&tasks, "again", finished("task_again_2", 2), 1);
        assert!(!tasks.contains_key("task_again_1"), "fixture: 1 evicted");
        // A late refresh re-publishes the evicted task.
        retention.insert(&tasks, "again", finished("task_again_1", 1), 1);
        assert!(tasks.contains_key("task_again_1"));
        retention.insert(&tasks, "again", finished("task_again_3", 3), 1);
        assert!(
            !tasks.contains_key("task_again_1") && !tasks.contains_key("1"),
            "a re-inserted evicted id was published without being listed"
        );
        assert!(tasks.contains_key("task_again_3"));
    }

    #[tokio::test]
    async fn saved_tasks_of_removed_names_restore_into_the_retired_list() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        // A finished move's record under its removed temp source, as fenced
        // startup restores it: readable, with no list for the removed name.
        let record: crate::index::manager::settings_tasks::SettingsTaskRecord =
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "task": finished("task_tmp_gone_1", 77),
                "tenant": "tmp_gone",
                "intent": {},
                "publications": [],
            }))
            .unwrap();
        manager.restore_settings_task(&record);
        assert!(manager.tasks.contains_key("task_tmp_gone_1"));
        assert_eq!(
            manager.task_retention.live_index_count(),
            0,
            "a restored record of a removed name started a list for it"
        );
        manager.graceful_shutdown().await;
    }

    #[test]
    fn completion_racing_a_retirement_finds_its_task_retired_and_starts_no_list() {
        let tasks = Arc::new(DashMap::new());
        let retention = Arc::new(TaskRetention::new());
        let mut pending = TaskInfo::new("task_racing_1".into(), 1, 1);
        retention.insert(&tasks, "racing", pending.clone(), 10);
        pending.status = TaskStatus::Succeeded;
        // The completion lands after retirement removed the name's list and
        // before its ids reach the retired list. It runs on its own thread;
        // retirement waits for it, at most 2 s, in case it is (rightly) blocked.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let completion = Arc::new(Mutex::new(None));
        retention.run_after_retire_lookup({
            let (tasks, retention, completion) = (
                Arc::clone(&tasks),
                Arc::clone(&retention),
                Arc::clone(&completion),
            );
            move || {
                let thread = std::thread::spawn(move || {
                    retention.insert(&tasks, "racing", pending, 10);
                    let _ = done_tx.send(());
                });
                *completion.lock().unwrap() = Some(thread);
                let _ = done_rx.recv_timeout(Duration::from_secs(2));
            }
        });
        retention.retire_index(&tasks, "racing");
        completion.lock().unwrap().take().unwrap().join().unwrap();
        assert_eq!(
            tasks.get("task_racing_1").unwrap().status,
            TaskStatus::Succeeded
        );
        assert_eq!(
            retention.live_index_count(),
            0,
            "a completion inside a retirement started a list for the removed name"
        );
    }

    #[test]
    fn retiring_an_index_hands_over_its_newest_100_finished_and_every_in_flight_task() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        retention.insert(
            &tasks,
            "big",
            TaskInfo::new("task_big_inflight".into(), 1, 1),
            2_000,
        );
        for n in 0..1_000_i64 {
            retention.insert(
                &tasks,
                "big",
                finished(&format!("task_big_{n}"), 10 + n),
                2_000,
            );
        }
        retention.retire_index(&tasks, "big");
        assert!(tasks.contains_key("task_big_inflight") && tasks.contains_key("1"));
        for n in 0..1_000_i64 {
            let held = tasks.contains_key(&format!("task_big_{n}"));
            assert_eq!(
                held,
                n >= 900,
                "task_big_{n} held={held}: retirement keeps only the newest 100 finished"
            );
            assert_eq!(tasks.contains_key(&(10 + n).to_string()), n >= 900);
        }
    }

    #[test]
    fn delete_task_of_the_first_of_50_retired_full_indexes_stays_readable() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        let mut numeric = 0;
        for index in 0..50 {
            let name = format!("full{index}");
            for n in 0..1_000 {
                numeric += 1;
                retention.insert(
                    &tasks,
                    &name,
                    finished(&format!("task_{name}_{n}"), numeric),
                    1_000,
                );
            }
            // The DELETE's own task is in flight when the index retires and
            // finishes just after, as on the HTTP path.
            numeric += 1;
            let mut delete = TaskInfo::new(format!("task_{name}_delete"), numeric, 1);
            retention.insert(&tasks, &name, delete.clone(), 1_000);
            retention.retire_index(&tasks, &name);
            delete.status = TaskStatus::Succeeded;
            retention.insert(&tasks, &name, delete, 1_000);
        }
        assert!(
            tasks.contains_key("task_full0_delete"),
            "49 later retirements evicted the first index's DELETE task"
        );
        assert!(tasks.len() <= 2 * MAX_RETIRED_TASKS);
    }

    #[tokio::test]
    async fn noop_moves_of_12000_absent_names_keep_no_list_and_stay_within_the_retired_bound() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        for n in 0..12_000 {
            // Source absent: the move answers with a no-op task under it.
            manager
                .move_index(&format!("gone{n}"), "dest")
                .await
                .unwrap();
        }
        let held = manager
            .tasks
            .iter()
            .filter(|e| e.key().starts_with("task_gone"))
            .count();
        assert!(
            held <= MAX_RETIRED_TASKS,
            "{held} no-op tasks of absent names held for a bound of 10,000"
        );
        assert_eq!(
            manager.task_retention.live_index_count(),
            0,
            "a no-op move of an absent name left a list for it"
        );
        manager.graceful_shutdown().await;
    }

    #[test]
    fn late_completion_of_a_task_dropped_at_retirement_republishes_nothing() {
        let tasks = DashMap::new();
        let retention = TaskRetention::new();
        for n in 0..=RETIRED_FINISHED_PER_INDEX as i64 {
            retention.insert(
                &tasks,
                "late",
                finished(&format!("task_late_{n}"), 1 + n),
                1_000,
            );
        }
        // The completion path read the task before retirement dropped it.
        let read = tasks.get("task_late_0").unwrap().clone();
        retention.retire_index(&tasks, "late");
        assert!(
            !tasks.contains_key("task_late_0"),
            "fixture: the oldest is dropped"
        );
        retention.refresh(&tasks, "late", read, 1_000);
        assert!(
            !tasks.contains_key("task_late_0") && !tasks.contains_key("1"),
            "a late completion republished a task dropped at retirement"
        );
        assert_eq!(
            retention.live_index_count(),
            0,
            "a late completion started a list for the deleted name"
        );
    }

    #[tokio::test]
    async fn failed_require_source_move_keeps_no_list_for_its_absent_source() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        let accepted = manager
            .accept_pending_move("missing_src", "dest", true, None, None)
            .unwrap();
        let job = accepted.job.unwrap();
        assert!(manager
            .move_index_for_task("missing_src", "dest", true, accepted.task_id, None)
            .await
            .is_err());
        // The HTTP job finishes the failed move like this.
        manager
            .finish_pending_move(&job.record, TaskStatus::Failed("source missing".into()))
            .unwrap();
        assert!(matches!(
            manager.get_task(&job.record.task.id).unwrap().status,
            TaskStatus::Failed(_)
        ));
        assert_eq!(
            manager.task_retention.live_index_count(),
            0,
            "a failed requireSource move left a list for its absent source"
        );
        manager.graceful_shutdown().await;
    }
}
