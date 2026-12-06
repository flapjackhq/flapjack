//! Test-only pauses at the existing configuration publication boundary.
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
pub type ConfigurationLoadHook = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub(super) static HOOKS: OnceLock<Mutex<HashMap<PathBuf, ConfigurationLoadHook>>> = OnceLock::new();

impl IndexManager {
    pub fn set_configuration_load_hook_for_test(&self, hook: ConfigurationLoadHook) -> impl Drop {
        HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(self.base_path.clone(), hook);
        HookGuard(self.base_path.clone())
    }
    pub(super) fn cache_load_checkpoint(&self, tenant: &str, kind: &str) {
        let hook = HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(&self.base_path)
            .cloned();
        if let Some(hook) = hook {
            hook(tenant, kind);
        }
    }
}

pub struct HookGuard(pub(super) PathBuf);
impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOKS.get().unwrap().lock().unwrap().remove(&self.0);
    }
}

/// Observe exactly the lifetime inside a per-index load-lock guard.
/// This is only built for tests/measurement, never the normal server.
pub(super) struct LoadLockProbe<'a> {
    manager: &'a IndexManager,
    tenant: &'a str,
    operation: &'static str,
}
impl Drop for LoadLockProbe<'_> {
    fn drop(&mut self) {
        self.manager.cache_load_checkpoint(
            self.tenant,
            &format!("{}-load-lock-releasing", self.operation),
        );
    }
}
impl IndexManager {
    pub(super) fn probe_load_lock_for_test<'a>(
        &'a self,
        tenant: &'a str,
        operation: &'static str,
    ) -> LoadLockProbe<'a> {
        self.cache_load_checkpoint(tenant, &format!("{}-load-lock-held", operation));
        LoadLockProbe {
            manager: self,
            tenant,
            operation,
        }
    }
}
