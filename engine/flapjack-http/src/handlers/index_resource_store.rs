//! Stub summary for index_resource_store.rs.
use flapjack::error::FlapjackError;
use flapjack::index::manager::{CreateCause, OpLogAppendReceipt};
use flapjack::index::replica::parse_replica_entry;
use flapjack::index::rules::{Rule, RuleStore};
use flapjack::index::settings::IndexSettings;
use flapjack::index::synonyms::{Synonym, SynonymStore};
use flapjack::IndexManager;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::AppState;

/// A held HA policy is retryable; other resource-file failures stay internal.
pub(crate) fn resource_read_error(error: FlapjackError) -> crate::error_response::HandlerError {
    match error {
        error @ FlapjackError::IndexPaused(_) => error.into(),
        other => crate::error_response::HandlerError::internal(other),
    }
}

/// A write that finds its index gone answers the missing-index 404; other
/// resource-file failures stay internal.
pub(crate) fn resource_write_error(error: FlapjackError) -> crate::error_response::HandlerError {
    match error {
        error @ FlapjackError::TenantNotFound(_) => error.into(),
        other => crate::error_response::HandlerError::internal(other),
    }
}

pub(crate) trait IndexResourceStore: Sized {
    type Item;

    const FILE_NAME: &'static str;
    const DELETE_OPLOG_OPERATION: &'static str;

    fn new_empty() -> Self;
    fn load(path: &Path) -> Result<Self, FlapjackError>;
    fn save(&self, path: &Path) -> Result<(), FlapjackError>;
    fn insert(&mut self, item: Self::Item);
    fn remove(&mut self, object_id: &str) -> bool;
    fn count(&self) -> usize;
    fn invalidate(manager: &IndexManager, index_name: &str);
}

impl IndexResourceStore for RuleStore {
    type Item = Rule;

    const FILE_NAME: &'static str = "rules.json";
    const DELETE_OPLOG_OPERATION: &'static str = "delete_rule";

    fn new_empty() -> Self {
        Self::new()
    }

    fn load(path: &Path) -> Result<Self, FlapjackError> {
        RuleStore::load(path)
    }

    fn save(&self, path: &Path) -> Result<(), FlapjackError> {
        RuleStore::save(self, path)
    }

    fn insert(&mut self, item: Self::Item) {
        RuleStore::insert(self, item);
    }

    fn remove(&mut self, object_id: &str) -> bool {
        RuleStore::remove(self, object_id).is_some()
    }

    fn count(&self) -> usize {
        self.all().len()
    }

    fn invalidate(manager: &IndexManager, index_name: &str) {
        manager.invalidate_rules_cache(index_name);
    }
}

impl IndexResourceStore for SynonymStore {
    type Item = Synonym;

    const FILE_NAME: &'static str = "synonyms.json";
    const DELETE_OPLOG_OPERATION: &'static str = "delete_synonym";

    fn new_empty() -> Self {
        Self::new()
    }

    fn load(path: &Path) -> Result<Self, FlapjackError> {
        SynonymStore::load(path)
    }

    fn save(&self, path: &Path) -> Result<(), FlapjackError> {
        SynonymStore::save(self, path)
    }

    fn insert(&mut self, item: Self::Item) {
        SynonymStore::insert(self, item);
    }

    fn remove(&mut self, object_id: &str) -> bool {
        SynonymStore::remove(self, object_id).is_some()
    }

    fn count(&self) -> usize {
        self.values().count()
    }

    fn invalidate(manager: &IndexManager, index_name: &str) {
        manager.invalidate_synonyms_cache(index_name);
    }
}

pub(crate) fn resource_path<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
) -> PathBuf {
    manager.base_path.join(index_name).join(S::FILE_NAME)
}

pub(crate) fn load_existing_store<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
) -> Result<Option<S>, FlapjackError> {
    let primary = if manager.ha_log().is_some() {
        manager.ha_replica_primary(index_name)?
    } else {
        None
    };
    let name = primary.as_deref().unwrap_or(index_name);
    let path = resource_path::<S>(manager, name);
    // Read as one tree: between a publication's two renames the file is
    // absent, which must not answer "not found" or an empty store.
    manager.read_index_files(name, || {
        if !path.exists() {
            return Ok(None);
        }
        S::load(&path).map(Some)
    })
}

/// `load_existing_store` on the blocking pool. A read that overlaps a
/// publication's renames waits on the index's load lock, which must not park
/// an async worker (as `restrictions::settings_for_search_read_async` does).
pub(crate) async fn load_existing_store_async<S>(
    state: &Arc<AppState>,
    index_name: &str,
) -> Result<Option<S>, FlapjackError>
where
    S: IndexResourceStore + Send + 'static,
{
    let manager = Arc::clone(&state.manager);
    let index_name = index_name.to_owned();
    tokio::task::spawn_blocking(move || load_existing_store::<S>(&manager, &index_name))
        .await
        .map_err(|error| FlapjackError::Io(format!("resource read worker failed: {error}")))?
}

pub(crate) async fn load_store_or_empty_async<S>(
    state: &Arc<AppState>,
    index_name: &str,
) -> Result<S, FlapjackError>
where
    S: IndexResourceStore + Send + 'static,
{
    Ok(load_existing_store_async::<S>(state, index_name)
        .await?
        .unwrap_or_else(S::new_empty))
}

pub(crate) fn load_store_or_empty<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
) -> Result<S, FlapjackError> {
    Ok(load_existing_store::<S>(manager, index_name)?.unwrap_or_else(S::new_empty))
}

pub(crate) fn save_resource_item<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
    item: S::Item,
) -> Result<(), FlapjackError> {
    save_resource_item_with_cause::<S>(manager, index_name, item, CreateCause::Other)
}

/// Save one item, creating a missing index for `cause` first.
pub(crate) fn save_resource_item_with_cause<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
    item: S::Item,
    cause: CreateCause,
) -> Result<(), FlapjackError> {
    manager.create_tenant_with_cause(index_name, cause)?;

    // Read, change and write under the load lock a scoped copy publishes under.
    manager.with_configuration_load_lock(index_name, || {
        let path = resource_path::<S>(manager, index_name);
        let mut store = load_store_or_empty::<S>(manager, index_name)?;
        store.insert(item);
        store.save(&path)?;
        S::invalidate(manager, index_name);
        Ok(())
    })
}

/// TODO: Document save_resource_batch.
pub(crate) fn save_resource_batch<S, I>(
    manager: &IndexManager,
    index_name: &str,
    items: I,
    replace_existing: bool,
) -> Result<S, FlapjackError>
where
    S: IndexResourceStore,
    I: IntoIterator<Item = S::Item>,
{
    save_resource_batch_with_cause(
        manager,
        index_name,
        items,
        replace_existing,
        CreateCause::Other,
    )
}

/// Save a batch of items, creating a missing index for `cause` first.
pub(crate) fn save_resource_batch_with_cause<S, I>(
    manager: &IndexManager,
    index_name: &str,
    items: I,
    replace_existing: bool,
    cause: CreateCause,
) -> Result<S, FlapjackError>
where
    S: IndexResourceStore,
    I: IntoIterator<Item = S::Item>,
{
    manager.create_tenant_with_cause(index_name, cause)?;

    manager.with_configuration_load_lock(index_name, || {
        let path = resource_path::<S>(manager, index_name);
        let mut store = if replace_existing {
            S::new_empty()
        } else {
            load_store_or_empty::<S>(manager, index_name)?
        };

        for item in items {
            store.insert(item);
        }

        store.save(&path)?;
        S::invalidate(manager, index_name);
        Ok(store)
    })
}

/// TODO: Document delete_resource_item.
pub(crate) fn delete_resource_item<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
    object_id: &str,
) -> Result<bool, FlapjackError> {
    manager.with_configuration_load_lock(index_name, || {
        let path = resource_path::<S>(manager, index_name);
        let Some(mut store) = load_existing_store::<S>(manager, index_name)? else {
            return Ok(false);
        };

        if !store.remove(object_id) {
            return Ok(false);
        }

        store.save(&path)?;
        S::invalidate(manager, index_name);
        Ok(true)
    })
}

/// An existing physical index acknowledges even an absent item. Retain the
/// deletion in its oplog so replicated or retried deletes converge.
pub(crate) async fn delete_resource_item_and_publish<S: IndexResourceStore>(
    state: &Arc<AppState>,
    index_name: &str,
    object_id: &str,
) -> Result<Option<OpLogAppendReceipt>, FlapjackError> {
    if !super::replicas::has_physical_index_data(state, index_name)
        && !resource_path::<S>(state.manager.as_ref(), index_name).exists()
    {
        return Ok(None);
    }
    let epoch = state.manager.observe_index_epoch(index_name)?;
    let accepted = {
        let _admission = state.manager.guard_index_epoch(index_name, epoch)?;
        let removed = delete_resource_item::<S>(state.manager.as_ref(), index_name, object_id)?;
        removed || super::replicas::has_physical_index_data(state, index_name)
    };
    if !accepted {
        return Ok(None);
    }
    state
        .manager
        .append_oplog_at_epoch(
            index_name,
            S::DELETE_OPLOG_OPERATION,
            serde_json::json!({"objectID": object_id}),
            epoch,
        )
        .await
        .map(Some)
}

pub(crate) fn clear_resource_store<S: IndexResourceStore>(
    manager: &IndexManager,
    index_name: &str,
) -> Result<(), FlapjackError> {
    let path = resource_path::<S>(manager, index_name);
    flapjack::index::durable_remove_file(&path)?;

    S::invalidate(manager, index_name);
    Ok(())
}

/// TODO: Document forward_store_to_replicas.
pub(crate) fn forward_store_to_replicas<S: IndexResourceStore>(
    manager: &IndexManager,
    primary_index_name: &str,
    store: &S,
) -> Result<(), FlapjackError> {
    let settings_path = manager
        .base_path
        .join(primary_index_name)
        .join("settings.json");
    if !settings_path.exists() {
        return Ok(());
    }

    let primary_settings = IndexSettings::load(&settings_path)?;
    let Some(replicas) = primary_settings.replicas else {
        return Ok(());
    };

    for replica_str in replicas {
        let parsed = parse_replica_entry(&replica_str)?;
        let replica_name = parsed.name();
        let replica_dir = manager.base_path.join(replica_name);
        if !replica_dir.exists() {
            continue;
        }

        let replica_path = replica_dir.join(S::FILE_NAME);
        store.save(&replica_path)?;
        S::invalidate(manager, replica_name);
    }

    Ok(())
}

#[cfg(test)]
#[path = "index_resource_store_tests.rs"]
mod tests;
