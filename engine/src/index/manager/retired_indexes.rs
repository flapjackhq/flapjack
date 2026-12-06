//! Deleted directories never share the live index namespace.
use super::publication::{fsync_dir, reject_symlinked_managed_path};
use super::{IndexManager, TenantId};
use crate::error::{FlapjackError, Result};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError},
};

const RETIRED: &str = ".retired_indexes";

impl IndexManager {
    /// Take a live index out of the namespace in one rename, under its load
    /// lock. A load holds that lock while it opens the tree and re-checks the
    /// name under it, so a reader sees the whole tree or 404, never a partly
    /// erased one. Callers hold the name's write fences; the returned
    /// generation is erased by [`Self::erase_retired_index`] after they are
    /// released. `record_name` holds the name as after an HTTP DELETE.
    pub(super) fn retire_live_index(
        &self,
        tenant_id: &TenantId,
        record_name: bool,
        #[cfg_attr(not(any(test, feature = "test-support")), allow(unused_variables))]
        operation: &'static str,
    ) -> Result<PathBuf> {
        let retired = {
            let load_lock = self.tenant_load_lock(tenant_id);
            #[cfg(any(test, feature = "test-support"))]
            self.cache_load_checkpoint(tenant_id, &format!("{operation}-before-load-lock"));
            // Retirement discards the runtime left by a panicked loader.
            let _loading = load_lock.lock().unwrap_or_else(PoisonError::into_inner);
            #[cfg(any(test, feature = "test-support"))]
            let _probe = self.probe_load_lock_for_test(tenant_id, operation);
            self.clear_tenant_runtime_state(tenant_id);
            self.admission_stores.remove(tenant_id);
            #[cfg(test)]
            if self
                .fail_next_tenant_removal
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(io::Error::other("injected tenant removal failure").into());
            }
            let retired = prepare(&self.base_path)?;
            fs::rename(self.base_path.join(tenant_id), &retired)?;
            // Its tasks stay readable from the engine-wide retired list; a
            // re-created index of this name starts a new list.
            self.task_retention.retire_index(&self.tasks, tenant_id);
            // A folder later created or copied in under this name brings its
            // own client task numbers: read its floor again.
            self.forget_task_floor(tenant_id);
            // Admission remains fenced until the name hold has been recorded.
            self.deleted_names.record_if(record_name, tenant_id);
            retired
        };
        self.tenant_load_locks
            .remove_if(tenant_id, |_, lock| Arc::strong_count(lock) == 1);
        Ok(retired)
    }

    /// Erase a retired generation in the background, after every fence on
    /// the name is released: the erase is never part of a write refusal.
    /// `erase_first` removes the operation's own parked files first. A
    /// failure leaves only retired files, which startup erases.
    pub(super) fn erase_retired_index(
        &self,
        name: &str,
        operation: &'static str,
        retired: PathBuf,
        erase_first: impl FnOnce() -> Result<()> + Send + 'static,
    ) {
        let owner = self.self_weak.upgrade();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(owner) = &owner {
                owner.cache_load_checkpoint(&name, &format!("{operation}-before-remove"));
            }
            let result = erase_first().and_then(|()| remove(&retired).map_err(FlapjackError::from));
            if let Err(error) = result {
                tracing::error!(%error, tenant = %name, operation, path = %retired.display(), "retired index cleanup deferred to startup");
                #[cfg(any(test, feature = "test-support"))]
                if let Some(owner) = &owner {
                    owner.cache_load_checkpoint(&name, &format!("{operation}-cleanup-failed"));
                }
            }
            drop(owner);
        });
    }
}

pub(super) fn prepare(base: &Path) -> io::Result<PathBuf> {
    let root = base.join(RETIRED);
    reject_symlinked_managed_path(&root, "retired index root")?;
    fs::create_dir_all(&root)?;
    fsync_dir(base)?;
    // Cleanup never shares a slot with another generation of this live name.
    Ok(root.join(uuid::Uuid::new_v4().to_string()))
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    let root = path
        .parent()
        .ok_or_else(|| io::Error::other("retired index has no parent"))?;
    reject_symlinked_managed_path(root, "retired index root")?;
    reject_symlinked_managed_path(path, "retired index")?;
    match fs::remove_dir_all(path) {
        Ok(()) => fsync_dir(root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn sync_rename(base: &Path) -> io::Result<()> {
    fsync_dir(base)?;
    fsync_dir(&base.join(RETIRED))
}

pub(super) fn sweep_at_startup(base: &Path) {
    sweep_root_at_startup(&base.join(RETIRED));
}

/// Also run for the analytics directory's per-deletion folders when the
/// collector is bound, once before serving.
pub(super) fn sweep_root_at_startup(root: &Path) {
    if let Err(error) = sweep(root) {
        // Garbage remains outside the live tree even if its erase needs retry.
        tracing::error!(%error, "retired index directory cleanup failed");
    }
}

fn sweep(root: &Path) -> io::Result<()> {
    reject_symlinked_managed_path(root, "retired index root")?;
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fsync_dir(root)
}
