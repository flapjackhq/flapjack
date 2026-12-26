//! Guard native record/vector publication and hold its failures before readers resume.
//!
//! One-stage HA releases this guard after a coherent native view is visible,
//! before task-history SQLite sync. A later certification failure reacquires
//! the guard to hold the generation; its already-visible task stays uncertain.
use crate::error::Result;
use crate::index::ha_log::HaIndexContext;
use crate::{FlapjackError, IndexManager};

pub(super) fn publish<T>(
    manager: &IndexManager,
    tenant: &str,
    context: Option<&HaIndexContext>,
    effect: impl FnOnce() -> Result<T>,
) -> Result<T> {
    publish_with_guard(manager, tenant, context, |_| effect())
}

pub(super) fn publish_with_guard<T>(
    manager: &IndexManager,
    tenant: &str,
    context: Option<&HaIndexContext>,
    effect: impl FnOnce(&std::sync::RwLockWriteGuard<'_, ()>) -> Result<T>,
) -> Result<T> {
    let lock = manager.ha_record_snapshot_lock(tenant);
    let publication = lock
        .write()
        .map_err(|_| FlapjackError::Io("HA record snapshot lock poisoned".into()))?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| effect(&publication)));
    if !matches!(&result, Ok(Ok(_))) {
        if let Some(context) = context {
            // During native publication, hold before exposing an inconsistent
            // record/cache pair. During later task certification, a coherent
            // pair was already visible: hold now, without claiming it failed.
            // Cold, unregistered recovery has no serving generation to hold.
            match &result {
                Ok(Err(error)) => context.fail_pipeline(error),
                Err(_) => context
                    .fail_pipeline(&FlapjackError::Io("HA record publication panicked".into())),
                Ok(Ok(_)) => unreachable!(),
            }
            #[cfg(feature = "vector-search")]
            manager.evict_ha_vector_cache(tenant);
        }
    }
    // Cleanup finished outside the unwind. Release normally so readers already
    // waiting on this lock reach the held-generation 503, not a poisoned-lock 500.
    drop(publication);
    match result {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
