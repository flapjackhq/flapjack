use flapjack::analytics::AnalyticsCollector;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
};

type Hook = Arc<dyn Fn() + Send + Sync>;
static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
pub(super) struct Guard(PathBuf);
impl Drop for Guard {
    fn drop(&mut self) {
        HOOKS.lock().unwrap().remove(&self.0);
    }
}
pub(super) fn set(collector: &AnalyticsCollector, hook: Hook) -> Guard {
    let key = collector.config().data_dir.clone();
    HOOKS.lock().unwrap().insert(key.clone(), hook);
    Guard(key)
}
pub(super) fn checkpoint(collector: &AnalyticsCollector) {
    let hook = HOOKS
        .lock()
        .unwrap()
        .get(&collector.config().data_dir)
        .cloned();
    if let Some(hook) = hook {
        hook();
    }
}
