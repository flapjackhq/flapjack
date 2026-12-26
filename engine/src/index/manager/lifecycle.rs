//! Stub summary for engine/src/index/manager/lifecycle.rs.
use super::recovery::{RecoveryDocumentContext, RecoverySeqWindow};
#[cfg(feature = "test-support")]
#[path = "idle_close_test_support.rs"]
mod idle_close_test_support;
mod pending_move;
mod replacement_prefix;
mod replica_population;
mod scoped_configuration;
use super::*;
use crate::index::oplog::{read_committed_seq, write_committed_seq, OpLog, OpLogEntry, OPLOG_DIR};
use crate::index::version_store::{VersionStore, VersionStoreError, VERSION_STORE_DIR};
pub(crate) use pending_move::MoveRequests;
use pending_move::PendingMove;
pub use pending_move::{AcceptedMove, MoveJob, MoveSignal};
#[cfg(feature = "test-support")]
pub use pending_move::{MoveTestAction, MoveTestPause, MoveTestStep};
#[cfg(test)]
use publication::activate_publication_for_test;
#[cfg(any(test, feature = "test-support"))]
use publication::PublicationFaultPoint;
use publication::{
    activate_publication_with_fence, invalid_publication, read_publication_epoch,
    read_strict_committed_seq, PreStagedActivationError, PreStagedPublication,
    PublicationActivationInputs, PublicationArtifactPlan, PublicationFenceEvidence,
    PublicationGenerationEvidence, PublicationPaths, PublicationPhase, PublicationStagingBaseline,
    PublicationTarget, PublicationTransactionId, PublicationWatermark, StagingBaselineIdentity,
    TantivyManagedInventory,
};
use std::error::Error;
#[cfg(test)]
use std::sync::{Arc as StdArc, Mutex as StdMutex, OnceLock as StdOnceLock};

#[cfg(test)]
type ReplacementReopenProofHook =
    StdArc<dyn Fn(&super::IndexManager, &str, &mut publication::PublicationJournal) + Send + Sync>;

#[cfg(test)]
static REPLACEMENT_REOPEN_PROOF_HOOK: StdOnceLock<StdMutex<Option<ReplacementReopenProofHook>>> =
    StdOnceLock::new();

#[cfg(test)]
type ImportStagingProofHook = StdArc<dyn Fn(&str) + Send + Sync>;

#[cfg(test)]
static IMPORT_STAGING_PROOF_HOOK: StdOnceLock<StdMutex<Option<ImportStagingProofHook>>> =
    StdOnceLock::new();

#[cfg(test)]
pub(crate) struct ReplacementReopenProofHookGuard {
    previous: Option<ReplacementReopenProofHook>,
}

#[cfg(test)]
pub(crate) struct ImportStagingProofHookGuard {
    previous: Option<ImportStagingProofHook>,
}

#[cfg(test)]
impl Drop for ReplacementReopenProofHookGuard {
    fn drop(&mut self) {
        *replacement_reopen_proof_hook().lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
impl Drop for ImportStagingProofHookGuard {
    fn drop(&mut self) {
        *import_staging_proof_hook().lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
fn replacement_reopen_proof_hook() -> &'static StdMutex<Option<ReplacementReopenProofHook>> {
    REPLACEMENT_REOPEN_PROOF_HOOK.get_or_init(|| StdMutex::new(None))
}

#[cfg(test)]
fn import_staging_proof_hook() -> &'static StdMutex<Option<ImportStagingProofHook>> {
    IMPORT_STAGING_PROOF_HOOK.get_or_init(|| StdMutex::new(None))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationArtifactMode {
    MoveWithSource,
    PreserveDestination,
}

enum TenantQuiesceFence {
    Admission {
        _fence: publication::PublicationAdmissionFence,
    },
    Epoch {
        _fence: publication::PublicationEpochFence,
    },
}

struct ReplacementTenantQuiesce {
    _quiesce: TenantQuiesce,
}

impl PublicationArtifactMode {
    fn operation_name(self) -> &'static str {
        match self {
            Self::MoveWithSource => "move",
            Self::PreserveDestination => "replace",
        }
    }
}

/// Test faults after a delete's rename, by data directory. Steps 1 (fsync)
/// and 2 (analytics memory purge) fail after running; steps 3 (marker clear)
/// and 4 (analytics quarantine retirement) fail instead of running.
#[cfg(test)]
static POST_RETIREMENT_FAULTS: StdMutex<Vec<(PathBuf, u8)>> = StdMutex::new(Vec::new());

impl super::IndexManager {
    #[cfg(test)]
    pub(crate) fn fail_next_tenant_removal_for_test(&self) {
        self.fail_next_tenant_removal
            .store(true, AtomicOrdering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_after_post_retirement_step_for_test(&self, step: u8) {
        POST_RETIREMENT_FAULTS
            .lock()
            .unwrap()
            .push((self.base_path.clone(), step));
    }

    /// Report an injected failure for a post-retirement step.
    fn post_retirement_fault(&self, _step: u8) -> Result<()> {
        #[cfg(test)]
        {
            let mut faults = POST_RETIREMENT_FAULTS.lock().unwrap();
            if let Some(at) = faults
                .iter()
                .position(|(base, step)| *base == self.base_path && *step == _step)
            {
                faults.remove(at);
                return Err(FlapjackError::Io(format!(
                    "injected failure after post-retirement step {_step}"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn is_task_terminal(status: &TaskStatus) -> bool {
        !matches!(status, TaskStatus::Enqueued | TaskStatus::Processing)
    }

    /// One boundary across cached, fenced and reopened Index instances.
    /// Runtime eviction never removes it. HA publication and vector reads share
    /// it; failed-vector rollback also uses it to preserve the record boundary.
    #[cfg(feature = "s3-snapshots")]
    pub fn ha_record_snapshot_lock(&self, tenant: &str) -> Arc<std::sync::RwLock<()>> {
        self.ha_record_snapshot_locks
            .get_or_init(DashMap::new)
            .entry(tenant.to_owned())
            .or_insert_with(|| Arc::new(std::sync::RwLock::new(())))
            .clone()
    }

    fn finish_pending_analytics_deletion(&self, target: &PublicationTarget) -> Result<()> {
        let collector = self.analytics_collector.get().ok_or_else(|| {
            FlapjackError::Config(
                "pending analytics deletion requires the configured collector".to_string(),
            )
        })?;
        // An absent tenant has no live directory to carry analytics retirement.
        // Keep the existing analytics-only quarantine; never recreate the index.
        let quarantine = collector
            .config()
            .index_deletion_quarantine_path(target.as_str());
        if !quarantine.exists() {
            collector
                .stage_index_deletion(target.as_str(), &quarantine)
                .map_err(FlapjackError::Io)?;
        }
        collector
            .finish_index_deletion(target.as_str(), &quarantine)
            .map_err(FlapjackError::Io)?;
        publication::clear_analytics_purge_pending(&self.base_path, target)
    }

    fn reconcile_absent_tenant_deletion(&self, tenant_id: &TenantId, path: &Path) -> Result<()> {
        let target = PublicationTarget::new(tenant_id.as_str())?;
        let pending = publication::analytics_purge_is_pending(&self.base_path, &target)?;
        let analytics_root = self.analytics_collector.get().map(|collector| {
            collector
                .config()
                .target_artifact_paths(target.as_str())
                .index_root
        });
        let analytics_exist = match analytics_root.as_ref().map(std::fs::symlink_metadata) {
            Some(Ok(_)) => true,
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
            Some(Err(error)) => return Err(error.into()),
            None => false,
        };
        let epoch_paths = publication::publication_epoch_paths_for_target_path(
            &self.base_path.join(target.as_str()),
        );
        let publication_evidence_exists =
            match epoch_paths.lock.parent().map(std::fs::symlink_metadata) {
                Some(Ok(_)) => true,
                Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
                Some(Err(error)) => return Err(error.into()),
                None => false,
            };
        if !pending && !analytics_exist && !publication_evidence_exists {
            return Err(FlapjackError::TenantNotFound(tenant_id.to_string()));
        }
        // Existing analytics or a durable purge marker is real lifecycle
        // evidence and must be reconciled under the target fence. A wholly
        // absent target returns above without inventing a namespace/lock.
        let _target_fence = publication::fence_publication_admission(&self.base_path, &target)
            .map_err(|error| {
                FlapjackError::Io(format!("analytics deletion target fence failed: {error}"))
            })?;
        if path.exists() {
            return Err(FlapjackError::IndexAlreadyExists(tenant_id.to_string()));
        }
        if !pending {
            publication::mark_analytics_purge_pending(&self.base_path, &target)?;
        }
        self.finish_pending_analytics_deletion(&target)?;
        Err(FlapjackError::TenantNotFound(tenant_id.to_string()))
    }

    pub(super) fn reconcile_pending_analytics_deletion_while_fenced(
        &self,
        target: &PublicationTarget,
    ) -> Result<()> {
        if !publication::analytics_purge_is_pending(&self.base_path, target)? {
            return Ok(());
        }
        let collector = self.analytics_collector.get().ok_or_else(|| {
            FlapjackError::Config(
                "pending analytics deletion requires the configured collector".to_string(),
            )
        })?;
        let quarantine = collector
            .config()
            .index_deletion_quarantine_path(target.as_str());
        if self.base_path.join(target.as_str()).exists() {
            collector
                .rollback_index_deletion(target.as_str(), &quarantine)
                .map_err(FlapjackError::Io)?;
            publication::clear_analytics_purge_pending(&self.base_path, target)
        } else {
            self.finish_pending_analytics_deletion(target)
        }
    }

    #[cfg(test)]
    pub(crate) fn set_replacement_reopen_proof_hook_for_test(
        hook: impl Fn(&super::IndexManager, &str, &mut publication::PublicationJournal)
            + Send
            + Sync
            + 'static,
    ) -> ReplacementReopenProofHookGuard {
        let mut slot = replacement_reopen_proof_hook().lock().unwrap();
        ReplacementReopenProofHookGuard {
            previous: slot.replace(StdArc::new(hook)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_import_staging_proof_hook_for_test(
        hook: impl Fn(&str) + Send + Sync + 'static,
    ) -> ImportStagingProofHookGuard {
        let mut slot = import_staging_proof_hook().lock().unwrap();
        ImportStagingProofHookGuard {
            previous: slot.replace(StdArc::new(hook)),
        }
    }

    /// Create or load a tenant index, initializing default settings if the index is new.
    ///
    /// # Arguments
    ///
    /// * `tenant_id` - The tenant identifier, validated as a valid index name.
    ///
    /// # Returns
    ///
    /// Ok(()) if the tenant already exists and is loaded, or if creation succeeds. Errors if tenant ID is invalid or index creation fails.
    pub fn create_tenant(&self, tenant_id: &str) -> Result<()> {
        self.create_tenant_with_cause(tenant_id, CreateCause::Other)
    }

    /// Create or load a tenant index for `cause`. A write's own target is not
    /// created while its name is held after an HTTP DELETE: that answers the
    /// missing-index error and creates nothing. An existing index always loads.
    pub fn create_tenant_with_cause(&self, tenant_id: &str, cause: CreateCause) -> Result<()> {
        validate_index_name(tenant_id)?;
        let target = PublicationTarget::new(tenant_id)?;
        if publication::analytics_purge_is_pending(&self.base_path, &target)? {
            return Err(FlapjackError::Io(
                "index creation is blocked by pending analytics deletion".to_string(),
            ));
        }
        if self.loaded.contains_key(tenant_id) {
            if let Some(collector) = self.analytics_collector.get() {
                collector.activate_index(tenant_id);
            }
            return Ok(());
        }

        let path = self.base_path.join(tenant_id);
        if path.exists() {
            // A quiesce (copy, move, delete, snapshot) clears the runtime. A
            // write must reopen through the same load owner as reads: opening
            // its own copy here lets a concurrent read publish a second one,
            // and the queue then commits through one copy while reads are
            // served from the other, which never reloads.
            match self.get_or_load(tenant_id) {
                Ok(_) => {
                    if let Some(collector) = self.analytics_collector.get() {
                        collector.activate_index(tenant_id);
                    }
                    return Ok(());
                }
                Err(error @ FlapjackError::TenantNotFound(_)) => return Err(error),
                // No openable index yet: a creator may still be building it,
                // or one failed and left the folder. Decide under the load
                // lock below, where neither can be in progress.
                Err(_) => {}
            }
        }

        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "path-checked");
        // Initial creation is a target effect just like publication. Register it
        // with the existing admission owner so a create-only publication either
        // waits for a creator that started first or excludes one that arrives
        // while its staged tree is being committed. The fence lives under
        // `.publication`, so this never materializes a placeholder tenant.
        let observed_epoch = publication::capture_publication_epoch(&self.base_path, &target)
            .map_err(|error| Self::admission_epoch_error(tenant_id, error))?;
        let _creation_admission = publication::try_validate_publication_epoch_admission(
            &self.base_path,
            &target,
            observed_epoch,
        )
        .map_err(|error| Self::admission_epoch_error(tenant_id, error))?;
        // Checked under the creation admission guard: a name created and
        // deleted again before the guard was taken is still caught here.
        if cause == CreateCause::WriteTarget && self.deleted_names.is_held(tenant_id) {
            return Err(FlapjackError::TenantNotFound(tenant_id.to_string()));
        }
        // Build under the load lock, as a cold load opens: a second creator
        // or a read waits for the index instead of finding a half-built
        // folder. One process owns the data folder, so while this lock is
        // held no other creator of this name is alive. The lock is per name:
        // creates of other indexes do not wait.
        let load_lock = self.tenant_load_lock(tenant_id);
        let loading = load_lock.lock().map_err(|_| {
            FlapjackError::Tantivy(format!("tenant load lock poisoned for '{tenant_id}'"))
        })?;
        if self.loaded.contains_key(tenant_id) {
            // A read or another creator published it first.
        } else if path.join("meta.json").exists() {
            // Another creator finished it; load it as any reader would.
            drop(loading);
            self.get_or_load(tenant_id)?;
        } else if self.claimed_names.contains(tenant_id) || !new_index_folder_is_abandoned(&path)? {
            // Claimed for a later writer, or someone's state without an index
            // (a virtual replica's settings.json, an oplog to replay): not
            // ours to build over.
            return Err(FlapjackError::IndexPaused(tenant_id.to_string()));
        } else {
            std::fs::create_dir_all(&path)?;
            #[cfg(test)]
            self.cache_load_checkpoint(tenant_id, "new-folder");
            // Publish runtime state only after every required on-disk
            // artifact is durable: a failed create must not let a retry
            // return success from the cache over an incomplete tree.
            let index = initialize_new_tenant_tree(&path, Arc::clone(&self.writer_budget))?;
            #[cfg(test)]
            self.cache_load_checkpoint(tenant_id, "new-tree");
            self.loaded.insert(tenant_id.to_string(), index);
        }
        if let Some(collector) = self.analytics_collector.get() {
            collector.activate_index(tenant_id);
        }

        Ok(())
    }

    /// Reserve a new index name for a caller that fills its folder later
    /// without the load lock (a migration import's replica sidecar). Under
    /// the name's load lock: `Ok(false)` if the folder exists (the name is
    /// taken); otherwise the name is held and its empty folder made. A create
    /// refuses a held name under the same lock. The hold lives in memory, so
    /// no claim outlives this process: after a crash the empty folder is an
    /// abandoned one and the next create heals it.
    pub fn claim_index_folder(&self, name: &str) -> Result<bool> {
        validate_index_name(name)?;
        let path = self.base_path.join(name);
        let load_lock = self.tenant_load_lock(name);
        let _loading = load_lock.lock().map_err(|_| {
            FlapjackError::Tantivy(format!("tenant load lock poisoned for '{name}'"))
        })?;
        if self.claimed_names.contains(name) || std::fs::symlink_metadata(&path).is_ok() {
            return Ok(false);
        }
        self.claimed_names.insert(name.to_string());
        match std::fs::create_dir(&path) {
            Ok(()) => Ok(true),
            Err(error) => {
                self.claimed_names.remove(name);
                match error.kind() {
                    std::io::ErrorKind::AlreadyExists => Ok(false),
                    _ => Err(error.into()),
                }
            }
        }
    }

    /// Whether `name`'s folder holds no index and nothing but what a creator
    /// that died before its index existed leaves (the rule a create heals by),
    /// so there is nothing in it to load or count. Read without the load
    /// lock: a folder a create is building right now reads as abandoned for a
    /// moment, which to a walker is the same as a name not created yet.
    pub fn index_folder_is_abandoned(&self, name: &str) -> Result<bool> {
        validate_index_name(name)?;
        let path = self.base_path.join(name);
        if self.loaded.contains_key(name) || path.join("meta.json").exists() {
            return Ok(false);
        }
        if !path.exists() {
            // A publication renames a live folder aside and another into place;
            // absent only between those renames is a live index. This waits
            // only while renames run (never for a caller holding this name's
            // load lock: renames run under it) and creates no lock.
            return Ok(!publication::live_folder_after_renames(&path));
        }
        new_index_folder_is_abandoned(&path)
    }

    /// End a claim: the name is no longer held, and its folder is removed if
    /// the claimer left it empty (a written sidecar keeps it).
    pub fn release_index_folder_claim(&self, name: &str) {
        if validate_index_name(name).is_err() {
            return;
        }
        let load_lock = self.tenant_load_lock(name);
        let loading = load_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.claimed_names.remove(name);
        let _ = std::fs::remove_dir(self.base_path.join(name));
        drop(loading);
        drop(load_lock);
        // A released name usually stays absent: do not keep its lock.
        self.tenant_load_locks
            .remove_if(name, |_, lock| Arc::strong_count(lock) == 1);
    }

    /// Durably clear record data without replacing the index's resource tree.
    /// The existing admission fence drains the persistent writer before opening
    /// a maintenance writer. Rules, synonyms, metadata and future resources stay
    /// in place, as do the replication history and its clear-boundary evidence.
    pub async fn clear_index_documents(&self, tenant_id: &str) -> Result<()> {
        self.clear_index_documents_with_cause(tenant_id, CreateCause::Other)
            .await
    }

    /// Clear record data, creating a missing index for `cause` first.
    pub async fn clear_index_documents_with_cause(
        &self,
        tenant_id: &str,
        cause: CreateCause,
    ) -> Result<()> {
        self.clear_index_documents_inner(tenant_id, cause, false)
            .await
            .map(|_| ())
    }

    /// Clear and record the native effect before reopening write admission.
    pub async fn clear_index_documents_and_log_with_cause(
        &self,
        tenant_id: &str,
        cause: CreateCause,
    ) -> Result<OpLogEntry> {
        self.clear_index_documents_inner(tenant_id, cause, true)
            .await?
            .ok_or_else(|| FlapjackError::Io("clear did not record its operation".into()))
    }

    async fn clear_index_documents_inner(
        &self,
        tenant_id: &str,
        cause: CreateCause,
        record_clear: bool,
    ) -> Result<Option<OpLogEntry>> {
        validate_index_name(tenant_id)?;
        let tenant = tenant_id.to_string();
        let target = PublicationTarget::new(tenant_id)?;
        let path = self.base_path.join(tenant_id);
        // A cold index whose tree opens is opened by the clear itself below,
        // which settles its durable tail on the clear's own writer slot.
        // Loading it here would replay that tail on a second slot, refused at
        // once when the budget is full. Anything else goes through create,
        // including a tree that will not open (the load rebuilds it from its
        // oplog). The shortcut keeps create's analytics activation.
        let cold_on_disk = !self.loaded.contains_key(tenant_id)
            && path.join("meta.json").exists()
            && !publication::analytics_purge_is_pending(&self.base_path, &target)?
            && Index::open_with_budget(&path, Arc::new(self.writer_budget.one_writer_budget()))
                .is_ok();
        if !cold_on_disk {
            self.create_tenant_with_cause(tenant_id, cause)?;
        } else if let Some(collector) = self.analytics_collector.get() {
            collector.activate_index(tenant_id);
        }
        let quiesce = self.quiesce_replacement_tenant(tenant_id, &target).await?;
        // Wait for a writer slot as a queue writer does (idle holders yield,
        // busy ones are waited for up to the bound) before emptying the runtime
        // cache, so searches keep the cached reader while the clear waits. The
        // fence taken above keeps writes to this index refused meanwhile. The
        // wait blocks, so it runs on the blocking pool.
        let slot = {
            let (budget, tenant) = (Arc::clone(&self.writer_budget), tenant.clone());
            tokio::task::spawn_blocking(move || {
                crate::index::write_queue::wait_for_writer_slot(&budget, &tenant, || {
                    budget.acquire_writer()
                })
            })
            .await
            .map_err(|error| FlapjackError::Tantivy(format!("clear writer wait: {error}")))??
        };
        self.clear_tenant_runtime_state(&tenant);
        // The index opened here writes on the slot just taken: the replay and
        // the delete draw from a one-writer budget backed by it, so neither
        // asks the shared budget for a second slot. `slot` lives until the
        // index and its writers are dropped.
        let index = Arc::new(Index::open_with_budget(
            &path,
            Arc::new(self.writer_budget.one_writer_budget()),
        )?);
        // Settle a cold tenant's durable tail before deleting its records;
        // otherwise reopening after clear could replay older writes into it.
        self.recover_from_oplog(tenant_id, &index, &path)?;
        // Vector files are record data, not index configuration. They go
        // before the commit: a crash between the two leaves records without
        // vectors for a clear that failed and is retried, never stale vectors
        // after one that committed. The quiesce guard also retires the
        // in-memory vector view before reopening writes.
        Self::remove_persisted_vectors(&path)?;
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "clear-vectors-removed");
        let mut writer = index.writer()?;
        writer.delete_all_documents()?;
        writer.commit()?;
        writer.wait_merging_threads()?;
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "clear-committed");
        drop(index);
        drop(slot);
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "clear-effect-before-row");
        let entry = if record_clear {
            Some(
                self.append_oplog_while_quiesced(
                    tenant_id,
                    "clear_index",
                    serde_json::json!({"index_name": tenant_id}),
                )
                .await?,
            )
        } else {
            None
        };
        drop(quiesce);
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "clear-admission-released");
        // Reopen through the normal load owner so counts, readers and the next
        // write queue share the committed empty snapshot and saved tokenizers.
        self.get_or_load(tenant_id)?;
        Ok(entry)
    }

    /// Remove a tenant from the loaded cache without touching on-disk state.
    pub fn unload_tenant(&self, tenant_id: &str) {
        self.loaded.remove(tenant_id);
    }

    /// Hold this tenant in the production write-backpressure registry for an
    /// integration test, clearing the pause when the returned guard is dropped.
    #[cfg(feature = "test-support")]
    pub fn hold_write_backpressure_pause_for_test_support(
        &self,
        tenant_id: &str,
    ) -> Result<impl Drop> {
        validate_index_name(tenant_id)?;
        crate::index::write_queue::backpressure::hold_non_improving_pause_for_test(
            &self.base_path,
            tenant_id,
        )
    }

    /// Publish an open index to the cache, under its load lock.
    ///
    /// Every load of a stored index is published here: an opened copy
    /// (`get_or_load`, which `create_tenant` uses for an existing index) or
    /// a live write queue's index. Each starts its static rank build on its
    /// own thread; segments that already have their arrays are skipped. A
    /// fenced load is used once and dropped, so building for it is waste.
    pub(super) fn cache_loaded_index(&self, tenant_id: &str, index: Arc<Index>) -> Arc<Index> {
        let _ = index.searchable_paths();
        self.loaded
            .insert(tenant_id.to_string(), Arc::clone(&index));
        index.unbuilt_ranks().spawn();
        index
    }

    /// The per-index lock under which an open index is published to the cache;
    /// the same lock a publication holds while it renames trees out of and
    /// into this index's live name (see `publication::index_load_lock`).
    pub(super) fn tenant_load_lock(&self, tenant: &str) -> Arc<std::sync::Mutex<()>> {
        self.tenant_load_locks
            .entry(tenant.to_owned())
            .or_insert_with(|| publication::index_load_lock(&self.base_path.join(tenant)))
            .clone()
    }

    /// Read files of `tenant`'s folder by path as one tree. The answer comes
    /// from a read during which no publication renamed a tree out of or into
    /// the live name, so the brief absence between its two renames never reads
    /// as no settings, no rules, no synonyms or no vectors. It holds no lock
    /// while reading (see `publication::read_between_renames`); `read` must only
    /// read, and may run more than once.
    pub fn read_index_files<T>(&self, tenant: &str, read: impl FnMut() -> T) -> T {
        publication::read_between_renames(&self.base_path.join(tenant), read)
    }

    /// The load lock of an index whose folder exists; `None`, allocating
    /// nothing, for a name without one. A publication holds the lock while the
    /// folder is briefly absent between its two renames: wait them out (also a
    /// rollback that follows a promotion), so that gap reads as the index
    /// rather than as no index.
    pub(super) fn load_lock_if_present(&self, tenant: &str) -> Option<Arc<std::sync::Mutex<()>>> {
        let path = self.base_path.join(tenant);
        if !path.exists() && !publication::live_folder_after_renames(&path) {
            return None;
        }
        Some(self.tenant_load_lock(tenant))
    }

    /// Unload a tenant's index from memory.
    ///
    /// Removes the index from the cache, closing all file handles.
    /// Required before export/migration to ensure clean state.
    pub(super) fn clear_tenant_runtime_state(&self, tenant_id: &TenantId) {
        // The tenant's load lock goes only when nobody holds it: a holder clones
        // it under the same shard lock, and a replacement while a configuration
        // setter still holds the old one would let the next publisher interleave
        // with it. Removing it also drops a lock poisoned by a panic.
        self.tenant_load_locks
            .remove_if(tenant_id, |_, lock| Arc::strong_count(lock) == 1);
        self.oplogs.remove(tenant_id);
        self.loaded.remove(tenant_id);
        self.settings_cache.remove(tenant_id);
        self.rules_cache.remove(tenant_id);
        self.synonyms_cache.remove(tenant_id);
        #[cfg(feature = "vector-search")]
        self.vector_indices.remove(tenant_id);
        // Every publication that replaces the folder (copy, replica rebuild,
        // move, import) clears here after activation: the next id reads the
        // new folder's client task numbers again.
        self.forget_task_floor(tenant_id);
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "runtime-cleared");
    }

    pub fn unload(&self, tenant_id: &TenantId) -> Result<()> {
        self.invalidate_facet_cache(tenant_id);
        self.write_queues.remove(tenant_id);
        self.clear_tenant_runtime_state(tenant_id);
        Ok(())
    }

    /// Delete a tenant's index and all on-disk files, removing it from all runtime caches.
    ///
    /// Drains the persistent writer and merges, then durably retires the live
    /// directory. Erasure runs after releasing admission; a cleanup failure
    /// leaves only the unique retired generation for startup to remove.
    ///
    /// # Arguments
    ///
    /// * `tenant_id` - The tenant to delete.
    ///
    /// # Returns
    ///
    /// Ok(()) once the live name is durably absent; absence is idempotent.
    pub async fn delete_tenant(&self, tenant_id: &TenantId) -> Result<()> {
        self.delete_tenant_inner(tenant_id, false).await
    }

    /// Delete a tenant for an HTTP DELETE. When an index existed, its name is
    /// remembered for the deleted-index hold, so a write through a stale route
    /// cannot create it again as a side effect. Migration, query suggestions
    /// and HA share `delete_tenant` and do not record.
    pub async fn delete_tenant_for_request(&self, tenant_id: &TenantId) -> Result<()> {
        self.delete_tenant_inner(tenant_id, true).await
    }

    async fn delete_tenant_inner(&self, tenant_id: &TenantId, record_name: bool) -> Result<()> {
        validate_index_name(tenant_id)?;
        let path = self.base_path.join(tenant_id);
        if !path.exists() {
            // The DELETE's own task was listed under this name: retire it so a
            // name that never existed keeps no list.
            self.task_retention.retire_index(&self.tasks, tenant_id);
            #[cfg(feature = "s3-snapshots")]
            self.remove_ha_replica_views(tenant_id)?;
            let manager = self.self_weak.upgrade().ok_or_else(|| {
                FlapjackError::Io("index manager dropped during analytics deletion".into())
            })?;
            let tenant_id = tenant_id.clone();
            return tokio::task::spawn_blocking(move || {
                manager.reconcile_absent_tenant_deletion(&tenant_id, &path)
            })
            .await
            .map_err(|error| {
                FlapjackError::Io(format!("analytics deletion worker failed: {error}"))
            })?;
        }

        // Advance the durable epoch while quiescing so repair can distinguish an
        // intentional deletion from ambiguous lock-only residue. A failed drain
        // must abort deletion because no safe removal guarantee exists.
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "delete-before-quiesce");
        let target = PublicationTarget::new(tenant_id.as_str())?;
        let quiesce = self.quiesce_replacement_tenant(tenant_id, &target).await?;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "delete-holds-admission");
        let manager = self.self_weak.upgrade().ok_or_else(|| {
            FlapjackError::Io("index manager dropped during analytics deletion".into())
        })?;
        let tenant_id = tenant_id.clone();
        tokio::task::spawn_blocking(move || {
            manager.finish_delete_tenant(&tenant_id, record_name, target, path, quiesce)
        })
        .await
        .map_err(|error| FlapjackError::Io(format!("index deletion worker failed: {error}")))?
    }

    // Own the complete already-quiesced publication, including its fence, on
    // the blocking pool. Cancellation cannot release admission mid-deletion.
    fn finish_delete_tenant(
        &self,
        tenant_id: &TenantId,
        record_name: bool,
        target: PublicationTarget,
        path: PathBuf,
        quiesce: ReplacementTenantQuiesce,
    ) -> Result<()> {
        // A pending MOVE or preceding DELETE may remove this name while waiting.
        if !path.exists() {
            self.task_retention.retire_index(&self.tasks, tenant_id);
            self.reconcile_pending_analytics_deletion_while_fenced(&target)?;
            return Ok(());
        }
        #[cfg(feature = "s3-snapshots")]
        self.remove_ha_replica_views(tenant_id)?;
        if let Some(collector) = self.analytics_collector.get() {
            publication::mark_analytics_purge_pending(&self.base_path, &target)?;
            let quarantine = collector
                .config()
                .index_deletion_quarantine_path(target.as_str());
            if let Err(error) = collector.stage_index_deletion(tenant_id, &quarantine) {
                collector.activate_index(tenant_id);
                publication::clear_analytics_purge_pending(&self.base_path, &target)?;
                return Err(FlapjackError::Io(error));
            }
        }
        let retired = match self.retire_live_index(tenant_id, record_name, "delete") {
            Ok(retired) => retired,
            Err(error) => {
                if let Some(collector) = self.analytics_collector.get() {
                    let quarantine = collector
                        .config()
                        .index_deletion_quarantine_path(target.as_str());
                    collector
                        .rollback_index_deletion(tenant_id, &quarantine)
                        .map_err(FlapjackError::Io)?;
                    publication::clear_analytics_purge_pending(&self.base_path, &target)?;
                }
                return Err(error);
            }
        };
        // The name is retired. Nothing below may fail the request or hold the
        // name: each failure is logged and the eraser is still started.
        let continue_past = |step: &str, result: Result<()>| {
            if let Err(error) = result {
                tracing::error!(target = %tenant_id, %error, "{step} failed after index retirement");
            }
        };
        continue_past(
            "retirement fsync",
            super::retired_indexes::sync_rename(&self.base_path)
                .map_err(FlapjackError::from)
                .and_then(|()| self.post_retirement_fault(1)),
        );

        #[cfg(any(debug_assertions, feature = "test-support"))]
        crate::index::write_queue::record_writer_lifecycle_publication_checkpoint(
            tenant_id,
            "manager_delete_publication",
        );

        let collector = self.analytics_collector.get().cloned();
        let mut retired_analytics = None;
        if let Some(collector) = &collector {
            // Free the per-name quarantine, then drop the marker. If the move
            // fails the marker stays: a DELETE retry or startup erases the
            // quarantine under the name's lock. Until then creating the name
            // is refused.
            match self.post_retirement_fault(4).and_then(|()| {
                collector
                    .retire_staged_index_deletion(tenant_id)
                    .map_err(FlapjackError::Io)
            }) {
                Ok(retired) => {
                    retired_analytics = retired;
                    continue_past(
                        "analytics purge marker clear",
                        self.post_retirement_fault(3).and_then(|()| {
                            publication::clear_analytics_purge_pending(&self.base_path, &target)
                        }),
                    );
                }
                Err(error) => continue_past("analytics quarantine retirement", Err(error)),
            }
            // Old buffers are purged while still fenced.
            continue_past(
                "analytics memory purge",
                collector
                    .retire_index_memory(tenant_id)
                    .map_err(FlapjackError::Io)
                    .and_then(|()| self.post_retirement_fault(2)),
            );
            // From here the name's analytics behave as for a name that never
            // existed: whatever brings it back records events.
            collector.activate_index(tenant_id);
        }
        if let Err(error) =
            publication::retire_committed_publication_journals(&self.base_path, &target)
        {
            tracing::error!(
                target = %tenant_id,
                error = %error,
                "publication journal retirement remains pending after index deletion"
            );
        }
        crate::index::write_queue::backpressure::remove_tenant_state(&self.base_path, tenant_id);
        drop(quiesce);

        self.erase_retired_index(tenant_id, "delete", retired, move || {
            // A per-deletion folder: the name's analytics lock is not taken,
            // so a re-created index's analytics proceed during the erase.
            if let (Some(collector), Some(analytics)) = (collector, retired_analytics) {
                collector
                    .erase_retired_index_deletion(&analytics)
                    .map_err(FlapjackError::Io)?;
            }
            Ok(())
        });
        Ok(())
    }

    /// Queue an asynchronous tenant export to the given destination path. Creates a
    /// task, sends an `Export` command to the task queue, and returns the task ID
    /// for polling.
    pub fn export_tenant(&self, tenant_id: &TenantId, dest_path: PathBuf) -> Result<String> {
        validate_index_name(tenant_id)?;
        if dest_path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(FlapjackError::InvalidQuery(
                "export destination must not contain '..' path traversal".into(),
            ));
        }
        let numeric_id = self.next_numeric_task_id(tenant_id);
        let task_id = format!("export_{}_{}", tenant_id, uuid::Uuid::new_v4());
        let task = TaskInfo::new(task_id.clone(), numeric_id, 0);
        self.task_queue
            .enqueue_export(task, tenant_id.clone(), dest_path)?;

        Ok(task_id)
    }

    pub async fn export_tenant_wait(&self, tenant_id: &TenantId, dest_path: PathBuf) -> Result<()> {
        let task_id = self.export_tenant(tenant_id, dest_path)?;

        loop {
            let status = self.get_task(&task_id)?;
            match status.status {
                TaskStatus::Enqueued | TaskStatus::Processing => {
                    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
                }
                TaskStatus::Succeeded => return Ok(()),
                TaskStatus::Failed(e) => return Err(FlapjackError::Tantivy(e)),
            }
        }
    }

    /// Import a tenant's index from a source path.
    ///
    /// Quiesces any live destination writer through the canonical
    /// [`Self::quiesce_tenant`] contract, replaces the destination directory with
    /// the source contents, and leaves the tenant unloaded so the next access
    /// reopens exactly the imported generation. Draining the destination writer
    /// before publication is why this must be async: the persistent writer can
    /// only merge-quiesce by yielding to the runtime.
    pub async fn import_tenant(&self, tenant_id: &TenantId, src_path: &Path) -> Result<()> {
        validate_index_name(tenant_id)?;
        let base_path = self.base_path.clone();
        let target_tenant = tenant_id.clone();
        let source = src_path.to_path_buf();
        let publication = tokio::task::spawn_blocking(move || {
            stage_tenant_import(&base_path, target_tenant, &source)
        })
        .await
        .map_err(|error| {
            FlapjackError::Io(format!(
                "tenant import staging task failed for {tenant_id}: {error}"
            ))
        })??;

        // Stage before fencing so a source-copy failure neither lengthens the
        // destination outage nor leaves a lock-only namespace for an absent
        // tenant. Activation still holds the quiesce guard throughout.
        let _quiesce = match self.quiesce_tenant(tenant_id).await {
            Ok(quiesce) => quiesce,
            Err(error) => {
                return Err(
                    abort_import_after_quiesce_failure(publication, tenant_id, error).await,
                );
            }
        };

        #[cfg(any(debug_assertions, feature = "test-support"))]
        crate::index::write_queue::record_writer_lifecycle_publication_checkpoint(
            tenant_id,
            "manager_import_publication",
        );

        tokio::task::spawn_blocking(move || {
            publication
                .activate()
                .map_err(pre_staged_activation_error)?;
            Ok::<_, FlapjackError>(())
        })
        .await
        .map_err(|error| {
            FlapjackError::Io(format!(
                "tenant import activation task failed for {tenant_id}: {error}"
            ))
        })??;
        // The imported folder brings its own client task numbers.
        self.forget_task_floor(tenant_id);
        Ok(())
    }

    /// Move an index from source to destination path, cleaning up existing state.
    ///
    /// Validates both names, unloads the source tenant, removes the destination if it exists (whether in memory or on disk), then renames the source directory.
    ///
    /// # Arguments
    ///
    /// * `source` - The source index name.
    /// * `destination` - The destination index name.
    ///
    /// # Returns
    ///
    /// Ok with a TaskInfo for the operation, or an error if validation fails or the source doesn't exist.
    pub async fn move_index(&self, source: &str, destination: &str) -> Result<TaskInfo> {
        self.move_index_with_publication(
            source,
            destination,
            PublicationArtifactMode::MoveWithSource,
            None,
            None,
            None,
        )
        .await
    }

    /// Replace a live index's tenant contents while retaining its target-keyed sidecars.
    ///
    /// The source must be a staging tenant for the same logical index. Unlike
    /// [`Self::move_index`], this operation leaves destination query-suggestions
    /// and analytics control data under the destination key.
    pub(crate) async fn replace_index_contents(
        &self,
        source: &str,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
    ) -> Result<TaskInfo> {
        validate_index_name(source)?;
        validate_index_name(destination)?;
        if source == destination {
            return Err(FlapjackError::InvalidQuery(
                "Source and destination index names must differ".into(),
            ));
        }
        let source_path = self.base_path.join(source);
        if !source_path.exists() {
            return self.make_noop_task(source);
        }
        self.drain_target_write_queue(&source.to_owned()).await?;
        self.clear_tenant_runtime_state(&source.to_owned());
        let publication =
            PreStagedPublication::prepare(&self.base_path, PublicationTarget::new(destination)?)?;
        if let Err(error) = crate::index::utils::stage_index_tree_linking_segments(
            &source_path,
            &publication.paths().staging,
        ) {
            if let Err(cleanup) = publication.abort() {
                tracing::error!(%cleanup,"failed to abort replacement copy");
            }
            return Err(error);
        }
        let journal = self
            .publish_prepared_replacement(
                publication,
                destination,
                staging_baseline,
                #[cfg(feature = "test-support")]
                None,
            )
            .await?;
        if journal.is_none() {
            return self.make_noop_task(source);
        }
        // Keep the existing source retirement/task owner. The potentially large
        // copy and catch-up above ran before destination admission was closed.
        let retired = self.remove_moved_source(source, None, None).await?;
        self.clear_tenant_runtime_state(&source.to_owned());
        let task = self.make_operation_task(source, destination);
        self.erase_moved_source(source, retired);
        task
    }

    pub async fn replace_index_contents_from_pre_staged(
        &self,
        publication: PreStagedPublication,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
    ) -> Result<TaskInfo> {
        self.replace_index_contents_from_pre_staged_inner(
            publication,
            destination,
            staging_baseline,
            None,
            #[cfg(feature = "test-support")]
            None,
        )
        .await
    }

    /// Publish one crawler generation without materializing a first destination
    /// before the run has passed its final durable cancellation/deadline check.
    /// Existing destinations retain the replacement fence/delta path; a missing
    /// destination uses the existing create-only activation fence.
    pub(crate) async fn publish_crawler_from_pre_staged_with_reserved_task(
        &self,
        publication: PreStagedPublication,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        task: TaskInfo,
    ) -> Result<TaskInfo> {
        self.replace_index_contents_from_pre_staged_inner(
            publication,
            destination,
            staging_baseline,
            Some(task),
            #[cfg(feature = "test-support")]
            None,
        )
        .await
    }

    #[cfg(feature = "test-support")]
    pub async fn replace_index_contents_from_pre_staged_with_publication_fault_for_test_support(
        &self,
        publication: PreStagedPublication,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        fault: PublicationFaultPoint,
    ) -> Result<TaskInfo> {
        self.replace_index_contents_from_pre_staged_inner(
            publication,
            destination,
            staging_baseline,
            None,
            Some(fault),
        )
        .await
    }

    async fn replace_index_contents_from_pre_staged_inner(
        &self,
        publication: PreStagedPublication,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        reserved_task: Option<TaskInfo>,
        #[cfg(feature = "test-support")] publication_fault: Option<PublicationFaultPoint>,
    ) -> Result<TaskInfo> {
        self.publish_prepared_replacement(
            publication,
            destination,
            staging_baseline,
            #[cfg(feature = "test-support")]
            publication_fault,
        )
        .await?;
        match reserved_task {
            Some(task) => Ok(self.commit_reserved_noop_task(destination, task)),
            None => self.make_noop_task(destination),
        }
    }

    async fn publish_prepared_replacement(
        &self,
        publication: PreStagedPublication,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        #[cfg(feature = "test-support")] publication_fault: Option<PublicationFaultPoint>,
    ) -> Result<Option<publication::PublicationJournal>> {
        validate_index_name(destination)?;
        let target = PublicationTarget::new(destination)?;
        let paths = publication.paths().clone();
        let transaction = publication.transaction_id().clone();
        let result = async {
            let source_path = publication.paths().staging.clone();
            if !source_path.exists() {
                return Ok(None);
            }
            if staging_baseline.destination_was_absent() {
                // The create-only activation holds the same target fence as
                // a replacement. A target created since the cut is refused;
                // every error still reaches the common private-stage abort.
                let journal = publication.activate_create_only().map_err(|error| {
                    if error
                        .source()
                        .and_then(|source| source.downcast_ref::<FlapjackError>())
                        .is_some_and(|source| {
                            matches!(source, FlapjackError::IndexAlreadyExists(_))
                        })
                    {
                        FlapjackError::ReplacementDestinationCreated
                    } else {
                        pre_staged_activation_error(error)
                    }
                })?;
                ensure_committed_move(&journal)?;
                self.clear_tenant_runtime_state(&destination.to_string());
                return Ok(Some(journal));
            }
            let mut prefix = self
                .prepare_replacement_prefix_async(
                    "staging",
                    destination,
                    &source_path,
                    staging_baseline,
                )
                .await?;
            for pass in 1..=replacement_prefix::MAX_PREFIX_PASSES {
                let epoch = read_publication_epoch(&self.base_path, &target)
                    .map_err(|_| FlapjackError::ReplacementBaselineUnavailable)?;
                // Inspect committed work before draining any writer. A large
                // suffix stays entirely in private, open-admission catch-up.
                if self
                    .replacement_prefix_tail(destination, staging_baseline, epoch, &prefix, false)?
                    .is_none()
                {
                    if pass == replacement_prefix::MAX_PREFIX_PASSES {
                        return Err(FlapjackError::ReplacementCatchUpBusy);
                    }
                    prefix = self
                        .continue_replacement_prefix_async(
                            "staging",
                            destination,
                            &source_path,
                            staging_baseline,
                            prefix,
                        )
                        .await?;
                    continue;
                }
                let admission = self
                    .fence_quiesce_publication_admission(
                        &destination.to_owned(),
                        target.clone(),
                        false,
                    )
                    .await?;
                let replacement_quiesce = self
                    .finish_tenant_quiesce_preserving_runtime(
                        &destination.to_owned(),
                        TenantQuiesceFence::Admission { _fence: admission },
                    )
                    .await?;
                let epoch = read_publication_epoch(&self.base_path, &target)
                    .map_err(|_| FlapjackError::ReplacementBaselineUnavailable)?;
                let (tail, watermark) = match self.replacement_prefix_tail(
                    destination,
                    staging_baseline,
                    epoch,
                    &prefix,
                    true,
                )? {
                    Some(tail) => tail,
                    None => {
                        drop(replacement_quiesce);
                        if pass == replacement_prefix::MAX_PREFIX_PASSES {
                            return Err(FlapjackError::ReplacementCatchUpBusy);
                        }
                        prefix = self
                            .continue_replacement_prefix_async(
                                "staging",
                                destination,
                                &source_path,
                                staging_baseline,
                                prefix,
                            )
                            .await?;
                        continue;
                    }
                };
                self.finish_replacement_prefix(
                    "staging",
                    destination,
                    &source_path,
                    prefix,
                    &tail,
                    watermark,
                )?;
                let (previous, advanced) = match &replacement_quiesce._publication_fence {
                    TenantQuiesceFence::Admission { _fence } => {
                        _fence.advance_epoch(&self.base_path, &target, epoch)
                    }
                    TenantQuiesceFence::Epoch { .. } => {
                        unreachable!("catch-up uses non-advancing admission")
                    }
                }
                .map_err(|error| {
                    FlapjackError::Io(format!("replacement publication epoch advance: {error}"))
                })?;
                let fence_evidence = PublicationFenceEvidence::new(
                    previous,
                    advanced,
                    staging_baseline,
                    PublicationWatermark::new(watermark),
                )?;

                #[cfg(any(debug_assertions, feature = "test-support"))]
                crate::index::write_queue::record_writer_lifecycle_publication_checkpoint(
                    destination,
                    "manager_replace_publication",
                );
                let mut journal = self.activate_prepared_replacement(
                    publication,
                    fence_evidence,
                    #[cfg(feature = "test-support")]
                    publication_fault,
                )?;
                ensure_committed_move(&journal)?;
                self.clear_tenant_runtime_state(&destination.to_string());
                self.run_replacement_reopen_proof_hook(destination, &mut journal);
                self.certify_and_adopt_replacement(
                    destination,
                    PublicationArtifactMode::PreserveDestination,
                    &journal,
                )?;
                return Ok(Some(journal));
            }
            unreachable!("each bounded pass publishes, continues or refuses")
        }
        .await;
        if result.is_err() {
            // Only intact, unactivated private work belongs to this abort.
            // Journaled or uncertain activation remains owned by repair.
            let cleanup = (|| -> Result<()> {
                if !paths.journal.try_exists()?
                    && !paths.backup.try_exists()?
                    && paths.staging.is_dir()
                {
                    publication::abort_unjournaled_publication(
                        &self.base_path,
                        target,
                        &transaction,
                    )?;
                }
                Ok(())
            })();
            if let Err(error) = cleanup {
                tracing::error!(%error, destination, "replacement staging cleanup failed");
            }
        }
        result
    }

    fn activate_prepared_replacement(
        &self,
        publication: PreStagedPublication,
        fence: PublicationFenceEvidence,
        #[cfg(feature = "test-support")] fault: Option<PublicationFaultPoint>,
    ) -> Result<publication::PublicationJournal> {
        #[cfg(feature = "test-support")]
        if let Some(fault) = fault {
            return publication
                .activate_with_fence_and_checkpoint_panic_for_test_support(fence, fault)
                .map_err(pre_staged_activation_error);
        }
        #[cfg(test)]
        if let Some(hook) = publication::publication_hook_for_test(&self.base_path) {
            return publication
                .activate_with_fence_and_faults_for_test(fence, &*hook)
                .map_err(pre_staged_activation_error);
        }
        publication
            .activate_with_fence(fence)
            .map_err(pre_staged_activation_error)
    }

    /// Establish the build cut only after already admitted work has settled.
    /// Admission reopens for staging; the final replacement drains again at W.
    pub async fn capture_replacement_staging_baseline(
        &self,
        destination: &str,
    ) -> Result<PublicationStagingBaseline> {
        validate_index_name(destination)?;
        let path = self.base_path.join(destination);
        if !path.exists() {
            return Ok(
                PublicationStagingBaseline::new(0).with_identity(StagingBaselineIdentity::Absent)
            );
        }
        let target = PublicationTarget::new(destination)?;
        let _fence = self
            .fence_quiesce_publication_admission(&destination.to_string(), target.clone(), false)
            .await?;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(destination, "overlay-baseline-draining");
        self.drain_until_no_live_writer(&destination.to_string())
            .await?;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(destination, "overlay-baseline-drained");
        // Recheck under the fence: retirement can win after the first path probe.
        if !path.try_exists()? {
            return Ok(
                PublicationStagingBaseline::new(0).with_identity(StagingBaselineIdentity::Absent)
            );
        }
        let cut = read_committed_seq(&path);
        let identity = if cut == 0 {
            StagingBaselineIdentity::EmptyExisting(
                read_publication_epoch(&self.base_path, &target)
                    .map_err(|_| FlapjackError::ReplacementBaselineUnavailable)?,
            )
        } else {
            let row = self
                .get_or_create_oplog_result(destination)?
                .read_retained_row(cut)?
                .ok_or(FlapjackError::ReplacementHistoryUnavailable)?;
            StagingBaselineIdentity::CommittedRow(PublicationStagingBaseline::row_identity(&row)?)
        };
        Ok(PublicationStagingBaseline::new(cut).with_identity(identity))
    }

    #[cfg(test)]
    pub(crate) async fn move_index_with_fault_for_test(
        &self,
        source: &str,
        destination: &str,
        fault: PublicationFaultPoint,
    ) -> Result<TaskInfo> {
        self.move_index_with_publication(
            source,
            destination,
            PublicationArtifactMode::MoveWithSource,
            None,
            Some(fault),
            None,
        )
        .await
    }

    /// TODO: Document IndexManager.move_index_with_publication.
    async fn move_index_with_publication(
        &self,
        source: &str,
        destination: &str,
        artifact_mode: PublicationArtifactMode,
        staging_baseline: Option<PublicationStagingBaseline>,
        #[cfg(test)] fault: Option<PublicationFaultPoint>,
        #[cfg(not(test))] fault: Option<()>,
        // Set only by the pending-task HTTP move: it signals the fences, keeps
        // the destination's own sidecars, and records commit in its task.
        pending: Option<PendingMove>,
    ) -> Result<TaskInfo> {
        validate_index_name(source)?;
        validate_index_name(destination)?;
        if source == destination {
            return Err(FlapjackError::InvalidQuery(
                "Source and destination index names must differ".into(),
            ));
        }
        if artifact_mode == PublicationArtifactMode::PreserveDestination {
            let baseline = staging_baseline
                .ok_or_else(|| invalid_publication("replacement requires its original baseline"))?;
            return self
                .replace_index_contents(source, destination, baseline)
                .await;
        }
        if staging_baseline.is_some() {
            return Err(invalid_publication(
                "ordinary move cannot carry a replacement baseline",
            ));
        }
        let src_path = self.base_path.join(source);
        if !src_path.exists() {
            return self.make_noop_task(source);
        }

        // A search between draining and removal can otherwise reopen a writer
        // and cache the source again. Fence both move participants in name
        // order, as copies do, so reverse operations cannot wait cyclically.
        // Replacement callers retain their existing staging ownership.
        let mut source_quiesce = None;
        if artifact_mode == PublicationArtifactMode::MoveWithSource && source < destination {
            source_quiesce = Some(self.quiesce_tenant(&source.to_string()).await?);
        }
        let target = PublicationTarget::new(destination)?;
        let destination_publication_fence =
            self.advance_destination_publication_epoch(destination, &target)?;

        if artifact_mode == PublicationArtifactMode::MoveWithSource && source_quiesce.is_none() {
            source_quiesce = Some(self.quiesce_tenant(&source.to_string()).await?);
        }
        // A pending move may have waited on these fences for another operation
        // (a second move of the same pair) that already took the source away.
        if pending.is_some() && !src_path.exists() {
            return Err(FlapjackError::TenantNotFound(source.to_string()));
        }
        if source_quiesce.is_none() {
            self.drain_target_write_queue(&source.to_string()).await?;
            self.invalidate_facet_cache(source);
            self.clear_tenant_runtime_state(&source.to_string());
        }
        if artifact_mode == PublicationArtifactMode::MoveWithSource {
            self.drain_target_write_queue(&destination.to_string())
                .await?;
        }
        if let Some(pending) = &pending {
            self.check_copied_tree_links(
                destination,
                &src_path,
                pending.authorized_links.as_deref(),
            )?;
        }
        // Both indexes are fenced and drained: a write sent after this point is
        // refused until the move ends, so the HTTP answer may be sent now.
        if let Some(signal) = pending.as_ref().and_then(|pending| pending.signal.as_ref()) {
            signal.send_replace(MoveSignal::Fenced);
        }
        // Replacement callers use the private catch-up owner above. An ordinary
        // move has no replacement baseline or replacement watermark evidence.
        let fence_evidence = None;
        if artifact_mode == PublicationArtifactMode::MoveWithSource {
            self.invalidate_facet_cache(destination);
            self.clear_tenant_runtime_state(&destination.to_string());
        }

        let operation_name = artifact_mode.operation_name();
        let transaction = PublicationTransactionId::new(format!(
            "{}_{}",
            operation_name,
            uuid::Uuid::new_v4().simple()
        ))?;
        let (paths, inventory) = self.stage_publication_tree(source, &target, &transaction)?;
        if let Some(pending) = &pending {
            settings_tasks::SettingsTaskRecord::add_publication(
                &self.base_path,
                pending.task_id,
                target.clone(),
                transaction.clone(),
            )?;
        }
        #[cfg(feature = "test-support")]
        if pending.is_some() {
            self.move_test_step(MoveTestStep::Staged).await;
        }
        let keep_destination_sidecars = pending.is_some();
        let artifacts = match artifact_mode {
            PublicationArtifactMode::MoveWithSource => Some(PublicationArtifactPlan::for_move(
                &self.base_path,
                &self.publication_analytics_config(),
                source,
                &target,
                &transaction,
            )?),
            PublicationArtifactMode::PreserveDestination => None,
        };
        if let Some(artifacts) = artifacts.as_ref().filter(|_| !keep_destination_sidecars) {
            artifacts.stage()?;
        }
        let generation = PublicationGenerationEvidence::new(format!(
            "{}_{}_to_{}_{}",
            operation_name,
            source,
            destination,
            uuid::Uuid::new_v4().simple()
        ))?;
        let manifest = artifacts
            .as_ref()
            .filter(|_| !keep_destination_sidecars)
            .map(PublicationArtifactPlan::manifest)
            .unwrap_or_default();
        let mut journal = self.activate_lifecycle_publication(
            PublicationActivationInputs {
                paths: &paths,
                target,
                transaction_id: transaction,
                generation,
                manifest,
                inventory: &inventory,
            },
            fence_evidence,
            fault,
        )?;
        ensure_committed_move(&journal)?;
        if artifact_mode == PublicationArtifactMode::PreserveDestination {
            self.clear_tenant_runtime_state(&destination.to_string());
        }
        self.run_replacement_reopen_proof_hook(destination, &mut journal);
        self.certify_and_adopt_replacement(destination, artifact_mode, &journal)?;
        #[cfg(test)]
        if fault == Some(PublicationFaultPoint::BeforeSourceCleanup) {
            return Err(FlapjackError::InvalidQuery(
                "injected publication fault before source cleanup".into(),
            ));
        }
        let retired_source = self
            .remove_moved_source(source, pending.as_ref(), artifacts.as_ref())
            .await?;
        // Reads made before removal can also have populated resource caches.
        self.clear_tenant_runtime_state(&source.to_string());
        drop(destination_publication_fence);
        let task = self.make_operation_task(source, destination);
        // The old source tree is erased outside the write refusal.
        drop(source_quiesce);
        self.erase_moved_source(source, retired_source);
        task
    }

    fn activate_lifecycle_publication(
        &self,
        inputs: PublicationActivationInputs<'_>,
        fence_evidence: Option<PublicationFenceEvidence>,
        #[cfg(test)] fault: Option<PublicationFaultPoint>,
        #[cfg(not(test))] _fault: Option<()>,
    ) -> Result<publication::PublicationJournal> {
        #[cfg(test)]
        if let Some(fault) = fault {
            // Fault injection is only wired for the move path, which carries no
            // fence evidence; the replacement path never injects faults here.
            debug_assert!(fence_evidence.is_none());
            return activate_publication_for_test(inputs, fault);
        }
        #[cfg(test)]
        if let Some(hook) = publication::publication_hook_for_test(&self.base_path) {
            return publication::activate_publication_with_fence_and_faults_for_test(
                inputs,
                fence_evidence,
                &*hook,
            );
        }
        #[cfg(feature = "test-support")]
        if let Some((point, action)) = self.take_move_publication_test_hook() {
            return match action {
                MoveTestAction::Run(action) => {
                    publication::activate_publication_with_checkpoint_action_for_test_support(
                        inputs,
                        fence_evidence,
                        point,
                        action,
                    )
                }
                _ => publication::activate_publication_with_checkpoint_panic_for_test_support(
                    inputs,
                    fence_evidence,
                    point,
                ),
            };
        }
        activate_publication_with_fence(inputs, fence_evidence)
    }

    fn run_replacement_reopen_proof_hook(
        &self,
        #[cfg_attr(not(test), allow(unused_variables))] destination: &str,
        #[cfg_attr(not(test), allow(unused_variables))]
        journal: &mut publication::PublicationJournal,
    ) {
        #[cfg(test)]
        if let Some(hook) = replacement_reopen_proof_hook().lock().unwrap().clone() {
            hook(self, destination, journal);
        }
    }

    fn certify_and_adopt_replacement(
        &self,
        destination: &str,
        artifact_mode: PublicationArtifactMode,
        journal: &publication::PublicationJournal,
    ) -> Result<()> {
        if artifact_mode == PublicationArtifactMode::MoveWithSource {
            return Ok(());
        }
        let fence = journal.fence_evidence.as_ref().ok_or_else(|| {
            invalid_publication(
                "committed journal missing replacement fence evidence before reopen",
            )
        })?;
        self.verify_replacement_epoch_reopen(destination, journal, fence)?;
        self.verify_replacement_watermark_reopen(destination, fence)?;
        publication::adopt_fenced_publication(&self.base_path, journal)
    }

    fn verify_replacement_epoch_reopen(
        &self,
        destination: &str,
        journal: &publication::PublicationJournal,
        fence: &PublicationFenceEvidence,
    ) -> Result<()> {
        let durable_epoch =
            read_publication_epoch(&self.base_path, &journal.target).map_err(|error| {
                invalid_publication(format!(
                    "durable publication epoch for {destination} is not readable before reopen: {error}"
                ))
            })?;
        if durable_epoch != fence.epoch_new() {
            return Err(invalid_publication(format!(
                "durable publication epoch for {destination} is {durable_epoch:?}, expected {:?} before reopen",
                fence.epoch_new()
            )));
        }
        Ok(())
    }

    fn verify_replacement_watermark_reopen(
        &self,
        destination: &str,
        fence: &PublicationFenceEvidence,
    ) -> Result<()> {
        let promoted_seq = read_strict_committed_seq(&self.base_path.join(destination))?;
        let watermark = fence.watermark().value();
        if promoted_seq != watermark {
            return Err(invalid_publication(format!(
                "promoted committed_seq for {destination} is {promoted_seq}, expected watermark {watermark} before reopen"
            )));
        }
        Ok(())
    }

    fn advance_destination_publication_epoch(
        &self,
        destination: &str,
        target: &PublicationTarget,
    ) -> Result<publication::PublicationEpochFence> {
        let observed_epoch = publication::capture_publication_epoch(&self.base_path, target)
            .map_err(|error| {
                FlapjackError::Io(format!(
                    "publication epoch capture failed for {destination}: {error:?}"
                ))
            })?;
        publication::compare_and_advance_publication_epoch(&self.base_path, target, observed_epoch)
            .map_err(|error| {
                FlapjackError::Io(format!(
                    "publication epoch advance failed for {destination}: {error}"
                ))
            })
    }

    fn stage_publication_tree(
        &self,
        source: &str,
        target: &PublicationTarget,
        transaction: &PublicationTransactionId,
    ) -> Result<(PublicationPaths, TantivyManagedInventory)> {
        let paths = PublicationPaths::new(&self.base_path, target, transaction);
        std::fs::create_dir_all(paths.staging.parent().ok_or_else(|| {
            FlapjackError::InvalidQuery("publication staging path has no parent".into())
        })?)?;
        if paths.staging.exists() {
            std::fs::remove_dir_all(&paths.staging)?;
        }
        crate::index::utils::stage_index_tree_linking_segments(
            &self.base_path.join(source),
            &paths.staging,
        )?;

        let inventory = TantivyManagedInventory::from_existing_trees([
            paths.staging.as_path(),
            paths.target.as_path(),
        ])?;
        Ok((paths, inventory))
    }

    /// Validate an import's original cut before resuming source work. This
    /// drains under a brief admission fence but never captures a new baseline.
    pub async fn validate_replacement_staging_baseline(
        &self,
        destination: &str,
        baseline: PublicationStagingBaseline,
    ) -> Result<()> {
        validate_index_name(destination)?;
        let target = PublicationTarget::new(destination)?;
        let _fence = self
            .fence_quiesce_publication_admission(&destination.to_string(), target.clone(), false)
            .await?;
        self.drain_until_no_live_writer(&destination.to_string())
            .await?;
        if baseline.destination_was_absent() {
            return if self.base_path.join(destination).try_exists()? {
                Err(FlapjackError::ReplacementDestinationCreated)
            } else {
                Ok(())
            };
        }
        let epoch = read_publication_epoch(&self.base_path, &target)
            .map_err(|_| FlapjackError::ReplacementBaselineUnavailable)?;
        self.validate_replacement_staging_origin(destination, baseline, epoch)?;
        Ok(())
    }

    fn validate_replacement_staging_origin(
        &self,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        previous_epoch: publication::PublicationEpoch,
    ) -> Result<(Arc<OpLog>, u64)> {
        self.validate_replacement_origin_at_watermark(
            destination,
            staging_baseline,
            previous_epoch,
            true,
        )
    }

    fn validate_replacement_origin_at_watermark(
        &self,
        destination: &str,
        staging_baseline: PublicationStagingBaseline,
        previous_epoch: publication::PublicationEpoch,
        drained: bool,
    ) -> Result<(Arc<OpLog>, u64)> {
        let destination_path = self.base_path.join(destination);
        let baseline = staging_baseline.value();

        if staging_baseline.identity().is_none() {
            return Err(FlapjackError::ReplacementBaselineUnavailable);
        }
        if !destination_path.try_exists()? {
            return Err(FlapjackError::ReplacementDestinationChanged);
        }
        let oplog = self.get_or_create_oplog_result(destination)?;
        let watermark = if drained {
            self.prove_drained_destination_watermark(destination, &destination_path)?
        } else {
            // A nonempty cut cannot turn a missing sidecar into zero and
            // misreport a generation change during the open-admission pass.
            // The drained owner still requires exact equality at the final W.
            if baseline > 0 {
                read_strict_committed_seq(&destination_path)?;
            }
            oplog.committed_read_ceiling()?
        };
        if baseline > watermark {
            tracing::warn!(
                baseline,
                watermark,
                "replacement destination sequence domain regressed"
            );
            return Err(FlapjackError::ReplacementDestinationChanged);
        }

        match staging_baseline.identity() {
            Some(StagingBaselineIdentity::CommittedRow(expected)) => {
                let row = oplog
                    .read_retained_row(baseline)?
                    .ok_or(FlapjackError::ReplacementHistoryUnavailable)?;
                if PublicationStagingBaseline::row_identity(&row)? != expected {
                    return Err(FlapjackError::ReplacementDestinationChanged);
                }
            }
            Some(StagingBaselineIdentity::EmptyExisting(epoch)) if epoch == previous_epoch => {}
            Some(StagingBaselineIdentity::Absent) => {
                return Err(FlapjackError::ReplacementDestinationCreated)
            }
            _ => return Err(FlapjackError::ReplacementBaselineUnavailable),
        }
        Ok((oplog, watermark))
    }

    fn resolve_legacy_version_proofs(generation_path: &Path) -> Result<()> {
        if !generation_path.join(VERSION_STORE_DIR).exists() {
            return Ok(());
        }
        let retained =
            crate::index::oplog::retained_effect_entries(generation_path).map_err(|error| {
                version_store_alignment_error(VersionStoreError::AmbiguousProof(format!(
                    "retained oplog inventory is unreadable: {error}"
                )))
            })?;
        VersionStore::open(generation_path)
            .map_err(version_store_alignment_error)?
            .resolve_legacy_proofs_from_retained_entries(&retained)
            .map_err(version_store_alignment_error)?;
        Ok(())
    }

    /// Define `W` as the drained destination oplog high-water mark and strictly
    /// require the old generation's durable `committed_seq` sidecar to equal it.
    /// The sidecar read is fail-closed (never the recovery fail-open reader), so a
    /// missing, non-regular, malformed, or drifted value refuses the replacement.
    fn prove_drained_destination_watermark(
        &self,
        destination: &str,
        destination_path: &Path,
    ) -> Result<u64> {
        let watermark = self.get_or_create_oplog_result(destination)?.current_seq();
        let durable = read_strict_committed_seq(destination_path).map_err(|error| {
            invalid_publication(format!(
                "drained destination committed_seq is not strict watermark proof: {error}"
            ))
        })?;
        if durable != watermark {
            return Err(invalid_publication(format!(
                "drained destination committed_seq {durable} does not equal watermark {watermark}"
            )));
        }
        Ok(watermark)
    }

    /// Require the retained destination delta to cover every sequence in
    /// `(baseline, watermark]` exactly once, contiguously. A truncated or gapped
    /// delta fails closed rather than certifying an incomplete prefix as `W`.
    fn require_contiguous_delta(delta: &[OpLogEntry], baseline: u64, watermark: u64) -> Result<()> {
        let expected_len = (watermark - baseline) as usize;
        if delta.len() != expected_len {
            tracing::warn!(
                baseline,
                watermark,
                retained = delta.len(),
                required = expected_len,
                "replacement operation-log tail is incomplete"
            );
            return Err(FlapjackError::ReplacementHistoryUnavailable);
        }
        for (offset, entry) in delta.iter().enumerate() {
            let expected_seq = baseline + 1 + offset as u64;
            if entry.seq != expected_seq {
                tracing::warn!(
                    expected_seq,
                    actual_seq = entry.seq,
                    "replacement operation-log tail has a gap"
                );
                return Err(FlapjackError::ReplacementHistoryUnavailable);
            }
        }
        Ok(())
    }

    fn open_tenant_index_without_write_queue(&self, path: &Path) -> Result<Arc<Index>> {
        let index_languages = Self::read_index_languages(path);
        let indexed_separators = Self::read_indexed_separators(path);
        let keep_diacritics_on_characters = Self::read_keep_diacritics_on_characters(path);
        let custom_normalization = Self::read_custom_normalization(path);
        Index::open_with_languages_indexed_separators_and_keep_diacritics(
            path,
            Arc::clone(&self.writer_budget),
            &index_languages,
            &indexed_separators,
            &keep_diacritics_on_characters,
            &custom_normalization,
        )
        .map(Arc::new)
    }

    /// Copy an index through the canonical publication transaction.
    ///
    /// A full copy replaces the destination generation. A scoped copy replaces
    /// only the named configuration resources and preserves destination records
    /// and unselected resources, matching Algolia's operation-index contract.
    ///
    /// # Arguments
    ///
    /// * `source` - The source index name.
    /// * `destination` - The destination index name.
    /// * `scope` - Optional list of config files to copy. If None, copies the entire index directory.
    ///
    /// # Returns
    ///
    /// Ok with a TaskInfo for the operation, or an error if validation fails.
    pub async fn copy_index(
        &self,
        source: &str,
        destination: &str,
        scope: Option<&[String]>,
    ) -> Result<TaskInfo> {
        self.copy_index_inner(source, destination, scope, false, None)
            .await
            .map(|(task, _, _)| task)
    }

    /// The client-facing copy request. A scoped copy of only settings, rules
    /// and synonyms onto an existing destination may publish just those files
    /// and keep the destination's records and writer. Every other case falls
    /// back to [`Self::copy_index`]. A replicated copy replay calls
    /// [`Self::copy_index`] directly: its payload, not the local source, carries
    /// the authoritative configuration, so it always takes the full path.
    pub async fn copy_index_from_request(
        &self,
        source: &str,
        destination: &str,
        scope: Option<&[String]>,
        authorized_links: Option<&[String]>,
    ) -> Result<TaskInfo> {
        if let Some(scopes) = scope.filter(|scopes| {
            !scopes.is_empty()
                && scopes
                    .iter()
                    .all(|scope| matches!(scope.as_str(), "settings" | "rules" | "synonyms"))
        }) {
            validate_index_name(source)?;
            validate_index_name(destination)?;
            if source != destination {
                if let Some(task) =
                    self.copy_existing_configuration(source, destination, scopes, authorized_links)?
                {
                    return Ok(task);
                }
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        if authorized_links.is_some() {
            self.cache_load_checkpoint(destination, "copy-scope-fallback");
        }
        self.copy_index_inner(source, destination, scope, false, authorized_links)
            .await
            .map(|(task, _, _)| task)
    }

    /// Keep source and destination quiesced until the HTTP copy row is durable.
    pub async fn copy_index_requiring_source_held(
        &self,
        source: &str,
        destination: &str,
        authorized_links: Option<&[String]>,
    ) -> Result<GuardedIndexCopy<'_>> {
        let (task, copied, guards) = self
            .copy_index_inner(source, destination, None, true, authorized_links)
            .await?;
        Ok(GuardedIndexCopy {
            manager: self,
            source: source.to_owned(),
            task,
            copied,
            guards,
        })
    }

    async fn copy_index_inner(
        &self,
        source: &str,
        destination: &str,
        scope: Option<&[String]>,
        require_source: bool,
        authorized_links: Option<&[String]>,
    ) -> Result<(TaskInfo, bool, Vec<TenantQuiesce>)> {
        validate_index_name(source)?;
        validate_index_name(destination)?;
        if source == destination {
            return Err(FlapjackError::InvalidQuery(
                "Source and destination index names must differ".into(),
            ));
        }

        let src_path = self.base_path.join(source);
        let dest_path = self.base_path.join(destination);
        let source_exists = src_path.is_dir();

        // Acquire both admission fences in name order. This makes reverse copies
        // (A->B and B->A) converge on the same lock order instead of deadlocking.
        let mut participants = vec![destination.to_string()];
        if source_exists || require_source {
            participants.push(source.to_string());
        }
        participants.sort();
        participants.dedup();
        let mut quiesce_guards = Vec::with_capacity(participants.len());
        let source_exists = if require_source {
            // Decide under both admission fences before draining either index.
            // A no-op must not close the destination's writer or clear its runtime.
            let mut fences = Vec::with_capacity(participants.len());
            for participant in participants {
                let target = PublicationTarget::new(&participant)?;
                let fence = self
                    .fence_quiesce_publication_admission(&participant, target, true)
                    .await?;
                fences.push((participant, fence));
            }
            // An oplog-only directory can survive a legacy copy/delete race.
            // Use the physical-index marker, as Tantivy's index existence check does.
            if !self.has_physical_index(source) {
                return self
                    .make_operation_task(source, destination)
                    .map(|task| (task, false, Vec::new()));
            }
            for (participant, fence) in fences {
                quiesce_guards.push(
                    self.finish_tenant_quiesce(
                        &participant,
                        TenantQuiesceFence::Admission { _fence: fence },
                    )
                    .await?,
                );
            }
            true
        } else {
            for participant in participants {
                quiesce_guards.push(self.quiesce_tenant(&participant).await?);
            }
            source_exists
        };

        let target = PublicationTarget::new(destination)?;
        let publication = PreStagedPublication::prepare(&self.base_path, target)?;
        let staging_path = publication.paths().staging.clone();

        let staging_result = (|| -> Result<()> {
            match scope {
                None if source_exists => crate::index::utils::stage_index_tree_linking_segments(
                    &src_path,
                    &staging_path,
                )?,
                None => {
                    drop(initialize_new_tenant_tree(
                        &staging_path,
                        Arc::clone(&self.writer_budget),
                    )?);
                }
                Some(scopes) => {
                    if dest_path.is_dir() {
                        copy_dir_recursive(&dest_path, &staging_path)?;
                    } else {
                        drop(initialize_new_tenant_tree(
                            &staging_path,
                            Arc::clone(&self.writer_budget),
                        )?);
                    }
                    apply_scoped_index_copy(
                        source_exists.then_some(src_path.as_path()),
                        &staging_path,
                        scopes,
                    )?;
                }
            }
            if scope.is_none_or(|scopes| scopes.iter().any(|scope| scope == "settings")) {
                self.check_copied_tree_links(destination, &staging_path, authorized_links)?;
            }
            Ok(())
        })();

        if let Err(staging_error) = staging_result {
            return match publication.abort() {
                Ok(()) => Err(staging_error),
                Err(cleanup_error) => Err(FlapjackError::Io(format!(
                    "copy staging failed: {staging_error}; staging cleanup failed: {cleanup_error}"
                ))),
            };
        }

        publication
            .activate()
            .map_err(pre_staged_activation_error)?;
        self.clear_tenant_runtime_state(&destination.to_string());
        if !require_source {
            drop(quiesce_guards);
            return self
                .make_operation_task(source, destination)
                .map(|task| (task, true, Vec::new()));
        }
        self.make_operation_task(source, destination)
            .map(|task| (task, true, quiesce_guards))
    }

    /// Gracefully shut down all write queues, flushing pending writes.
    ///
    /// Drops all write queue senders (triggering final batch flush in each
    /// write task), then awaits every write task handle to completion.
    pub async fn graceful_shutdown(&self) {
        let _ = self.drain_all_write_queues().await;
    }

    /// Drain every write queue and surface the first worker failure.
    ///
    /// This is the result-bearing form of [`Self::graceful_shutdown`] for
    /// publication paths that must abort instead of logging and continuing.
    pub async fn drain_all_write_queues(&self) -> Result<()> {
        let handles: Vec<_> = self
            .write_task_handles
            .iter()
            .map(|r| r.key().clone())
            .collect();
        let mut first_error = None;
        for tenant_id in handles {
            if let Err(error) = self.drain_target_write_queue(&tenant_id).await {
                tracing::error!(
                    "[shutdown] Write queue for '{}' failed: {}",
                    tenant_id,
                    error
                );
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) async fn drain_target_write_queue(&self, tenant_id: &TenantId) -> Result<()> {
        drop(self.write_queues.remove(tenant_id));
        let Some(handle) = self
            .write_task_handles
            .get(tenant_id)
            .map(|entry| entry.value().clone())
        else {
            return Ok(());
        };

        match handle.drain(tenant_id.clone()).await {
            Ok(()) => {
                tracing::info!("[shutdown] Write queue for '{}' drained", tenant_id);
                self.write_task_handles
                    .remove_if(tenant_id, |_, current| current.same_handle(&handle));
                Ok(())
            }
            Err(error) => {
                #[cfg(feature = "s3-snapshots")]
                if let Some(context) = self
                    .ha_log()
                    .and_then(|log| log.index_context(tenant_id))
                    .filter(|context| {
                        context.stopped()
                            && context.pipeline_check().is_err()
                            && handle.closed_ha_pipeline_generation() == Some(context.generation())
                    })
                {
                    // Both stages and native merges ended for this exact owner.
                    // ACKed rows are canonical before takeover, even if old APPLY
                    // was unfinished. Only its expected fence may be discarded.
                    self.write_task_handles
                        .remove_if(tenant_id, |_, current| current.same_handle(&handle));
                    if matches!(error, FlapjackError::HaWriterSuperseded)
                        && context.retiring_superseded()
                    {
                        return Ok(());
                    }
                }
                Err(error)
            }
        }
    }

    /// Canonical tenant quiesce contract shared by every path that removes,
    /// replaces, exports, imports, or publishes over a tenant directory.
    ///
    /// The ordered sequence is: stop write admission by dropping the write-queue
    /// sender, await the write worker's merge-quiescent close through
    /// [`Self::drain_target_write_queue`] (which retires the drained handle after
    /// merge threads finish), then clear every loaded runtime cache so the next
    /// access reopens the tenant from the freshly published on-disk generation.
    /// The worker's retained `channel_closed` / `merge_quiesced` writer-lifecycle
    /// event makes the ordered drain observable to callers and tests, and must be
    /// recorded before any publication checkpoint the caller emits.
    ///
    /// Runtime state is cleared even when the drain reports an error so a failed
    /// commit cannot leave a stale cached generation behind; the drain error is
    /// returned so every caller aborts before reading, publishing, or removing
    /// the tenant directory without the quiesce guarantee.
    ///
    /// The returned [`TenantQuiesce`] guard is the closing-worker admission
    /// handoff: admission stays fenced until the caller finishes reading,
    /// replacing, or removing the tenant tree and drops it.
    pub async fn quiesce_tenant(&self, tenant_id: &TenantId) -> Result<TenantQuiesce> {
        self.quiesce_tenant_checked(tenant_id, || Ok(())).await
    }

    pub(crate) async fn quiesce_tenant_checked<F: FnOnce() -> Result<()>>(
        &self,
        tenant_id: &TenantId,
        check: F,
    ) -> Result<TenantQuiesce> {
        let target = PublicationTarget::new(tenant_id.as_str())?;
        // Fence admission *before* dropping the sender. Between sender removal and
        // the worker's merge-quiescent close there is no queue for a write to land
        // in, so an unfenced admission would spawn a replacement writer behind the
        // drain and race the caller's read/replace/remove of the same tree.
        let admission_fence = self
            .fence_quiesce_publication_admission(tenant_id, target, false)
            .await?;
        check()?;
        self.finish_tenant_quiesce(
            tenant_id,
            TenantQuiesceFence::Admission {
                _fence: admission_fence,
            },
        )
        .await
    }

    async fn quiesce_replacement_tenant(
        &self,
        tenant_id: &str,
        target: &PublicationTarget,
    ) -> Result<ReplacementTenantQuiesce> {
        // Advancing the epoch waits on its condvar and file lock for as long as
        // another publication of this index (an earlier clear waiting for a
        // writer slot) holds it, so it runs on the blocking pool.
        let epoch_fence = {
            let manager = self.self_weak.upgrade().ok_or_else(|| {
                FlapjackError::Tantivy("index manager dropped during quiesce".into())
            })?;
            let (destination, target) = (tenant_id.to_string(), target.clone());
            tokio::task::spawn_blocking(move || {
                manager.advance_destination_publication_epoch(&destination, &target)
            })
            .await
            .map_err(|error| FlapjackError::Tantivy(format!("epoch advance wait: {error}")))??
        };
        let tenant_id = tenant_id.to_string();
        let quiesce = self
            .finish_tenant_quiesce_preserving_runtime(
                &tenant_id,
                TenantQuiesceFence::Epoch {
                    _fence: epoch_fence,
                },
            )
            .await?;
        Ok(ReplacementTenantQuiesce { _quiesce: quiesce })
    }

    async fn finish_tenant_quiesce(
        &self,
        tenant_id: &TenantId,
        publication_fence: TenantQuiesceFence,
    ) -> Result<TenantQuiesce> {
        self.invalidate_facet_cache(tenant_id);
        let drain_result = self.drain_until_no_live_writer(tenant_id).await;
        self.clear_tenant_runtime_state(tenant_id);
        #[cfg(any(debug_assertions, feature = "test-support"))]
        crate::index::write_queue::record_writer_lifecycle_publication_checkpoint(
            tenant_id,
            "manager_quiesce_admission_fenced",
        );
        drain_result.map(|()| TenantQuiesce {
            #[cfg(feature = "vector-search")]
            tenant_id: tenant_id.clone(),
            _publication_fence: publication_fence,
            #[cfg(feature = "vector-search")]
            vector_indices: Arc::clone(&self.vector_indices),
        })
    }

    async fn finish_tenant_quiesce_preserving_runtime(
        &self,
        tenant_id: &TenantId,
        publication_fence: TenantQuiesceFence,
    ) -> Result<TenantQuiesce> {
        self.invalidate_facet_cache(tenant_id);
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "overlay-fence-draining");
        self.drain_until_no_live_writer(tenant_id).await?;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "overlay-fence-drained");
        #[cfg(any(debug_assertions, feature = "test-support"))]
        crate::index::write_queue::record_writer_lifecycle_publication_checkpoint(
            tenant_id,
            "manager_quiesce_admission_fenced",
        );
        Ok(TenantQuiesce {
            #[cfg(feature = "vector-search")]
            tenant_id: tenant_id.clone(),
            _publication_fence: publication_fence,
            #[cfg(feature = "vector-search")]
            vector_indices: Arc::clone(&self.vector_indices),
        })
    }

    /// Drain the tenant until it has no live write worker at all.
    ///
    /// A read that loads the tenant creates its write queue eagerly, and it can pass
    /// its fence check in the instant before the fence is registered — so a single
    /// drain can retire the worker it saw while a straggler is still being inserted.
    /// The fence bounds this: no admission and no further load-path creation can
    /// start once it is held, so the loop converges on the workers that were already
    /// in flight when it was taken.
    async fn drain_until_no_live_writer(&self, tenant_id: &TenantId) -> Result<()> {
        loop {
            self.drain_target_write_queue(tenant_id).await?;
            if !self.write_task_handles.contains_key(tenant_id) {
                return Ok(());
            }
        }
    }

    async fn fence_quiesce_publication_admission(
        &self,
        tenant_id: &TenantId,
        target: PublicationTarget,
        initialize_vacancy: bool,
    ) -> Result<publication::PublicationAdmissionFence> {
        let base_path = self.base_path.clone();
        let fence_tenant_id = tenant_id.clone();
        tokio::task::spawn_blocking(move || {
            let fence = if initialize_vacancy {
                publication::fence_publication_admission_with_vacancy(&base_path, &target)
            } else {
                publication::fence_publication_admission(&base_path, &target)
            };
            fence.map_err(|error| {
                FlapjackError::Io(format!(
                    "tenant quiesce admission fence failed for {fence_tenant_id}: {error}"
                ))
            })
        })
        .await
        .map_err(|error| {
            FlapjackError::Io(format!(
                "tenant quiesce admission fence task failed for {tenant_id}: {error}"
            ))
        })?
    }
}

/// Build every required artifact for a new tenant before callers publish it.
///
/// This is shared by ordinary creation and copy publication so neither path can
/// expose an index that lacks settings, metadata, or its committed watermark.
fn initialize_new_tenant_tree(
    path: &Path,
    budget: Arc<crate::index::memory::MemoryBudget>,
) -> Result<Arc<Index>> {
    std::fs::create_dir_all(path)?;
    let schema = crate::index::schema::Schema::builder().build();
    let index = Arc::new(Index::create_with_budget(path, schema, budget)?);
    IndexSettings::default().save(path.join("settings.json"))?;
    crate::index::index_metadata::IndexMetadata::load_or_create(path)?;
    write_committed_seq(path, 0)?;
    Ok(index)
}

/// Whether a folder without `meta.json` is one a creator made and then lost
/// before its index existed. Such a creator leaves nothing but Tantivy's own
/// dot files (its managed-file list, lock files, atomic-write temporaries).
/// Anything else is someone's state: a virtual replica's or HA view's
/// `settings.json`, an `oplog/` awaiting replay, vectors, HA replace staging.
/// A missing folder counts as abandoned. Call under the index's load lock.
fn new_index_folder_is_abandoned(path: &Path) -> Result<bool> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with('.') || !entry.file_type()?.is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Overlay selected Algolia configuration scopes in an unpublished tenant tree.
/// A missing source represents an empty/default index, so selected resources are
/// reset rather than accidentally preserving the destination's old value.
fn apply_scoped_index_copy(source: Option<&Path>, staging: &Path, scopes: &[String]) -> Result<()> {
    for scope in scopes {
        let filename = match scope.as_str() {
            "settings" => "settings.json",
            "synonyms" => "synonyms.json",
            "rules" => "rules.json",
            _ => continue,
        };
        let staged_file = staging.join(filename);
        let source_file = source.map(|root| root.join(filename));

        if let Some(source_file) = source_file.filter(|path| path.is_file()) {
            std::fs::copy(source_file, staged_file)?;
        } else if scope == "settings" {
            IndexSettings::default().save(staged_file)?;
        } else {
            match std::fs::remove_file(staged_file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn version_store_alignment_error(error: VersionStoreError) -> FlapjackError {
    FlapjackError::Io(format!("version-store alignment failed: {error}"))
}

fn stage_tenant_import(
    base_path: &Path,
    tenant_id: TenantId,
    source: &Path,
) -> Result<PreStagedPublication> {
    let target = PublicationTarget::new(tenant_id.clone())?;
    let publication = PreStagedPublication::prepare(base_path, target)?;
    #[cfg(test)]
    let hook = import_staging_proof_hook().lock().unwrap().clone();
    #[cfg(test)]
    if let Some(hook) = hook {
        hook(&tenant_id);
    }
    if let Err(error) = copy_dir_recursive(source, &publication.paths().staging) {
        if let Err(cleanup_error) = publication.abort() {
            return Err(FlapjackError::Io(format!(
                "tenant import staging failed: {error}; staging cleanup failed: {cleanup_error}"
            )));
        }
        return Err(error);
    }
    Ok(publication)
}

async fn abort_import_after_quiesce_failure(
    publication: PreStagedPublication,
    tenant_id: &str,
    quiesce_error: FlapjackError,
) -> FlapjackError {
    match tokio::task::spawn_blocking(move || publication.abort()).await {
        Ok(Ok(())) => quiesce_error,
        Ok(Err(cleanup_error)) => FlapjackError::Io(format!(
            "tenant import quiesce failed for {tenant_id}: {quiesce_error}; staging cleanup failed: {cleanup_error}"
        )),
        Err(join_error) => FlapjackError::Io(format!(
            "tenant import quiesce failed for {tenant_id}: {quiesce_error}; staging cleanup task failed: {join_error}"
        )),
    }
}

/// A completed guarded copy retaining its existing lifecycle fences for logging.
#[must_use = "complete guarded-copy logging before releasing its source fence"]
pub struct GuardedIndexCopy<'a> {
    manager: &'a super::IndexManager,
    source: String,
    task: TaskInfo,
    copied: bool,
    guards: Vec<TenantQuiesce>,
}

impl GuardedIndexCopy<'_> {
    pub fn task(&self) -> &TaskInfo {
        &self.task
    }
    pub fn copied(&self) -> bool {
        self.copied
    }

    /// Consume this copy while its source still owns the exclusive fence.
    pub async fn finish_log(self, payload: serde_json::Value) -> Result<Option<OpLogEntry>> {
        let result = if self.copied {
            self.manager
                .append_copy_oplog_while_quiesced(&self.source, payload)
                .await
                .map(Some)
        } else {
            Ok(None)
        };
        drop(self.guards);
        result
    }
}

/// RAII proof that a tenant is quiesced.
///
/// While this guard is alive the tenant has no live persistent writer and its
/// write admission is fenced, so the holder can read, replace, or remove the tenant
/// tree knowing no writer can appear behind it. Dropping the guard re-opens
/// admission; the next admitted write creates the replacement worker.
#[must_use = "the tenant is only quiesced while this guard is held"]
pub struct TenantQuiesce {
    #[cfg(feature = "vector-search")]
    tenant_id: TenantId,
    _publication_fence: TenantQuiesceFence,
    #[cfg(feature = "vector-search")]
    vector_indices:
        Arc<DashMap<TenantId, Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>>>,
}

#[cfg(feature = "vector-search")]
impl Drop for TenantQuiesce {
    fn drop(&mut self) {
        self.vector_indices.remove(&self.tenant_id);
    }
}

fn ensure_committed_move(journal: &publication::PublicationJournal) -> Result<()> {
    if journal.phase == PublicationPhase::Committed {
        Ok(())
    } else {
        Err(FlapjackError::InvalidQuery(format!(
            "move_index publication returned non-committed journal phase {:?}",
            journal.phase
        )))
    }
}

fn pre_staged_activation_error(error: PreStagedActivationError) -> FlapjackError {
    match error.source() {
        Some(source) => FlapjackError::InvalidQuery(format!(
            "pre-staged replacement activation failed at {:?}: {source}",
            error.stage()
        )),
        None => FlapjackError::InvalidQuery(format!(
            "pre-staged replacement activation failed at {:?}",
            error.stage()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn delete_tenant_succeeds_while_preserving_corrupt_publication_evidence() {
        let temp = TempDir::new().unwrap();
        let manager = super::IndexManager::new(temp.path());
        let tenant_id = "products".to_string();
        manager.create_tenant(&tenant_id).unwrap();

        let target = PublicationTarget::new(tenant_id.as_str()).unwrap();
        let transaction = PublicationTransactionId::new("txn_corrupt").unwrap();
        let paths = PublicationPaths::new(temp.path(), &target, &transaction);
        std::fs::create_dir_all(paths.journal.parent().unwrap()).unwrap();
        std::fs::write(&paths.journal, b"not-json").unwrap();

        manager.delete_tenant(&tenant_id).await.unwrap();

        assert!(
            !temp.path().join(&tenant_id).exists(),
            "tenant deletion must still remove the live tenant tree"
        );
        assert!(
            paths.journal.exists(),
            "corrupt publication evidence must remain available for later repair"
        );
    }
}
