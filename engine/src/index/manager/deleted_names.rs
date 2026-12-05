//! Names that an HTTP DELETE removed a short time ago.
//!
//! A client can still hold a route to an index for a while after another
//! client deleted it. A write through that route would otherwise create the
//! index again as a side effect, under the same name and with old leftovers
//! nobody can see. For the configured hold, such a write answers the
//! missing-index error instead. The record is in memory only: a restart
//! forgets it.
use super::{validate_index_name, IndexManager};
use crate::error::{FlapjackError, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Why an index is being created. Only the index that a write request
/// targets is subject to the deleted-name hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateCause {
    /// The index a write request names: the path's index, or a multi-index
    /// batch operation's own index.
    WriteTarget,
    /// Every other creation: explicit index creation, replicas a write is
    /// mirrored into, copies, moves, imports, followers and internal paths.
    Other,
}

pub(super) struct DeletedNames {
    hold_millis: AtomicU64,
    names: Mutex<HashMap<String, Instant>>,
}

impl DeletedNames {
    pub(super) fn new() -> Self {
        Self {
            hold_millis: AtomicU64::new(0),
            names: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn set_hold(&self, hold: Duration) {
        let millis = u64::try_from(hold.as_millis()).unwrap_or(u64::MAX);
        self.hold_millis.store(millis, Ordering::Release);
    }

    fn hold(&self) -> Duration {
        Duration::from_millis(self.hold_millis.load(Ordering::Acquire))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.names
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Remember that `name` was deleted now, when `requested` says an HTTP
    /// DELETE asked for it. With the hold at 0 nothing is kept.
    pub(super) fn record_if(&self, requested: bool, name: &str) {
        let hold = self.hold();
        if !requested || hold.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut names = self.lock();
        names.retain(|_, deleted_at| now.duration_since(*deleted_at) < hold);
        names.insert(name.to_string(), now);
    }

    /// Whether `name` was deleted less than the hold ago (monotonic clock).
    pub(super) fn is_held(&self, name: &str) -> bool {
        let hold = self.hold();
        if hold.is_zero() {
            return false;
        }
        self.lock()
            .get(name)
            .is_some_and(|deleted_at| deleted_at.elapsed() < hold)
    }

    /// Move a recorded deletion into the past, as if `age` had gone by.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn age_for_test(&self, name: &str, age: Duration) {
        if let Some(deleted_at) = self.lock().get_mut(name) {
            *deleted_at = deleted_at
                .checked_sub(age)
                .expect("test clock must be able to move a deletion into the past");
        }
    }
}

impl IndexManager {
    /// How long after an HTTP DELETE removed an index a write may not create
    /// that name again as a side effect. Zero (the default) turns this off.
    pub fn set_deleted_index_hold(&self, hold: std::time::Duration) {
        self.deleted_names.set_hold(hold);
    }

    /// Answer the missing-index error for a write to `tenant_id` while its
    /// name is held after a DELETE and no index exists under it. Handlers that
    /// answer before their task creates the index check here first.
    pub fn refuse_write_to_deleted_index(&self, tenant_id: &str) -> Result<()> {
        validate_index_name(tenant_id)?;
        if !self.base_path.join(tenant_id).exists() && self.deleted_names.is_held(tenant_id) {
            return Err(FlapjackError::TenantNotFound(tenant_id.to_string()));
        }
        Ok(())
    }

    /// Move a recorded deletion of `tenant_id` into the past by `age`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn age_deleted_index_for_test(&self, tenant_id: &str, age: std::time::Duration) {
        self.deleted_names.age_for_test(tenant_id, age);
    }
}
