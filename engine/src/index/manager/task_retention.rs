use crate::types::{TaskInfo, TaskStatus};
use dashmap::DashMap;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// Serializes task publication with retention so concurrent admissions cannot
/// all observe the same free slot and race past the per-tenant bound.
pub(crate) struct TaskRetention {
    admission: Mutex<BTreeSet<String>>,
}

impl TaskRetention {
    pub(crate) fn new() -> Self {
        Self {
            admission: Mutex::new(BTreeSet::new()),
        }
    }

    pub(crate) fn insert(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant_id: &str,
        task: TaskInfo,
        max_tasks: usize,
    ) {
        let mut guard = self
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if task.ha_registration_generation.is_some() {
            guard.insert(tenant_id.to_owned());
        }
        // Refresh aliases in place so readers never lose an already-published
        // task. Exclude this task from eviction just as a new reserved slot is.
        let reserved_slots = usize::from(!tasks.contains_key(&task.id));
        Self::evict_locked(
            tasks,
            tenant_id,
            max_tasks,
            reserved_slots,
            Some(&task.id),
            guard.contains(tenant_id),
        );
        tasks.insert(task.id.clone(), task.clone());
        tasks.insert(task.numeric_id.to_string(), task);
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn mark_ha_tenant(&self, tenant: &str) {
        self.admission
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(tenant.to_owned());
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn insert_replayed(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant: &str,
        task: TaskInfo,
        max_tasks: usize,
    ) {
        let mut guard = self.admission.lock().unwrap_or_else(|p| p.into_inner());
        guard.insert(tenant.to_owned());
        let reserved = usize::from(!tasks.contains_key(&task.id));
        Self::evict_locked(tasks, tenant, max_tasks, reserved, Some(&task.id), true);
        tasks.insert(task.id.clone(), task);
    }

    pub(crate) fn trim(
        &self,
        tasks: &DashMap<String, TaskInfo>,
        tenant_id: &str,
        max_tasks: usize,
    ) {
        let guard = self
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::evict_locked(
            tasks,
            tenant_id,
            max_tasks,
            0,
            None,
            guard.contains(tenant_id),
        );
    }

    fn evict_locked(
        tasks: &DashMap<String, TaskInfo>,
        tenant_id: &str,
        max_tasks: usize,
        reserved_slots: usize,
        protected_task_id: Option<&str>,
        exact_tenant: bool,
    ) {
        let write_prefix = format!("task_{tenant_id}_");
        let export_prefix = format!("export_{tenant_id}_");
        let tenant_tasks: Vec<_> = tasks
            .iter()
            .filter(|entry| {
                if exact_tenant {
                    entry
                        .key()
                        .strip_prefix("task_")
                        .or_else(|| entry.key().strip_prefix("export_"))
                        .and_then(|id| id.rsplit_once('_'))
                        .is_some_and(|(owner, _)| owner == tenant_id)
                } else {
                    entry.key().starts_with(&write_prefix)
                        || entry.key().starts_with(&export_prefix)
                }
            })
            .map(|entry| {
                (
                    entry.key().clone(),
                    entry.value().numeric_id,
                    entry.value().created_at,
                    entry.value().status.clone(),
                )
            })
            .collect();

        let target_removals = tenant_tasks
            .len()
            .saturating_add(reserved_slots)
            .saturating_sub(max_tasks);
        if target_removals == 0 {
            return;
        }

        // In-flight tasks stay visible for wait loops. If there are not enough
        // terminal tasks, the registry may temporarily exceed the cap until a
        // later terminal transition invokes retention again.
        let mut terminal_tasks: Vec<_> = tenant_tasks
            .into_iter()
            .filter(|(task_id, _, _, status)| {
                Some(task_id.as_str()) != protected_task_id
                    && !matches!(status, TaskStatus::Enqueued | TaskStatus::Processing)
            })
            .map(|(task_id, numeric_id, created_at, _)| (task_id, numeric_id, created_at))
            .collect();
        terminal_tasks.sort_by_key(|(_, _, created_at)| *created_at);
        for (task_id, numeric_id, _) in terminal_tasks.iter().take(target_removals) {
            tasks.remove(task_id);
            if exact_tenant {
                tasks.remove_if(&numeric_id.to_string(), |_, alias| alias.id == *task_id);
            } else {
                // Keep ordinary task-retention behaviour unchanged.
                tasks.remove(&numeric_id.to_string());
            }
        }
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
}
