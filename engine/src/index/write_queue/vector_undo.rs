//! Batch-local undo of staged vectors; saved files are never consulted.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::error::{FlapjackError, Result};
use crate::vector::index::VectorIndex;

type VectorCache = dashmap::DashMap<String, Arc<RwLock<VectorIndex>>>;

#[derive(Default)]
pub(super) struct VectorUndo(Mutex<Option<StagedVectors>>);

struct StagedVectors {
    index: Arc<RwLock<VectorIndex>>,
    created: bool,
    previous: HashMap<String, Option<Vec<f32>>>,
}

impl VectorUndo {
    /// Called under the vector write lock, before the first mutation of an id.
    pub(super) fn remember(
        &self,
        index: &Arc<RwLock<VectorIndex>>,
        guard: &VectorIndex,
        created: bool,
        id: &str,
    ) -> Result<()> {
        self.remember_with(index, created, id, || guard.get(id).map_err(vector_error))
    }

    /// A missing delete stages nothing. Reuse the fetched vector for undo.
    pub(super) fn remember_delete(
        &self,
        index: &Arc<RwLock<VectorIndex>>,
        guard: &VectorIndex,
        id: &str,
    ) -> Result<bool> {
        let Some(previous) = guard
            .get(id)
            .map_err(|error| FlapjackError::Tantivy(error.to_string()))?
        else {
            return Ok(false);
        };
        self.remember_with(index, false, id, || Ok(Some(previous)))?;
        Ok(true)
    }

    fn remember_with(
        &self,
        index: &Arc<RwLock<VectorIndex>>,
        created: bool,
        id: &str,
        previous: impl FnOnce() -> Result<Option<Vec<f32>>>,
    ) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        let state = state.get_or_insert_with(|| StagedVectors {
            index: Arc::clone(index),
            created,
            previous: HashMap::new(),
        });
        if !Arc::ptr_eq(&state.index, index) {
            return Err(FlapjackError::Io(
                "vector cache changed during batch staging".into(),
            ));
        }
        if let std::collections::hash_map::Entry::Vacant(entry) =
            state.previous.entry(id.to_owned())
        {
            entry.insert(previous()?);
        }
        Ok(())
    }

    /// Native commit owns the staged values from this point forward.
    pub(super) fn commit(&self) {
        self.0.lock().unwrap().take();
    }

    /// Restore this batch's ids in the same object captured by existing readers.
    /// No vector batch means no cache lookup, lock or filesystem work here.
    pub(super) fn rollback(&self, indices: &VectorCache, tenant: &str) -> Result<()> {
        let Some(state) = self.0.lock().unwrap().take() else {
            return Ok(());
        };
        let mut guard = state.index.write().map_err(|_| {
            FlapjackError::Io("vector index write lock poisoned during batch undo".into())
        })?;
        let mut failure = None;
        for (id, previous) in state.previous {
            let result = match previous {
                Some(vector) => guard.add(&id, &vector),
                None => match guard.remove(&id) {
                    Err(crate::vector::VectorError::DocumentNotFound { .. }) => Ok(()),
                    result => result,
                },
            };
            if let Err(error) = result {
                failure.get_or_insert_with(|| vector_error(error));
            }
        }
        let remove_empty = state.created && guard.is_empty();
        drop(guard);
        if remove_empty {
            indices.remove_if(tenant, |_, current| Arc::ptr_eq(current, &state.index));
        }
        failure.map_or(Ok(()), Err)
    }
}

fn vector_error(error: crate::vector::VectorError) -> FlapjackError {
    FlapjackError::Tantivy(format!("vector staging undo: {error}"))
}
