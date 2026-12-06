//! Stub summary for engine/src/index/manager/mod.rs.
use crate::error::{FlapjackError, Result};
use crate::index::oplog::{write_committed_seq, OpLog};
use crate::index::relevance::RelevanceConfig;
use crate::index::rules::{RuleEffects, RuleStore};
use crate::index::settings::IndexSettings;
use crate::index::synonyms::{Synonym, SynonymStore};
use crate::index::task_queue::TaskQueue;
use crate::index::utils::copy_dir_recursive;
use crate::index::write_queue::{
    admission::{WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket},
    create_write_queue, ReplicatedWriteOrigin, VectorWriteContext, WriteAction, WriteOp,
    WriteQueue, WriteQueueContext, WriteTaskHandle,
};
use crate::index::{memory::MemoryBudget, BulkBuildWriterConfig, Index};
use crate::query::algolia_filters::{
    facet_filters_to_ast, numeric_filters_to_ast, parse_optional_filters_grouped,
    tag_filters_to_ast,
};
use crate::query::{QueryExecutor, QueryParser};
use crate::text_normalization::{
    is_camel_case_attr_path, normalize_for_search, split_camel_case_words,
};
use crate::types::{
    Document, FieldValue, Filter, ScoredDocument, SearchResult, Sort, TaskInfo, TaskStatus,
    TenantId,
};
use dashmap::DashMap;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

pub(crate) const MAX_TASKS_PER_TENANT: usize = 1000;

fn current_epoch_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Maximum index name length in bytes.
const MAX_INDEX_NAME_BYTES: usize = 256;
/// Plain top-level paths in the shared data root that belong to server state.
///
/// Dot- and underscore-prefixed names are reserved by convention below, so this
/// list owns only the remaining exact collisions. New server components that
/// allocate a plain top-level path must add it here before shipping.
const SERVER_OWNED_DATA_ROOT_NAMES: &[&str] = &[
    "analytics",
    "autoheal_decisions.jsonl",
    "dashboard_sessions.json",
    "key_material.json",
    "keys.json",
    "migration_exports",
    "node.json",
    "security_sources.json",
    "ssl",
];

use super::{OptionalFilterSpecs, SearchOptions};

/// Validate that a tenant/index name is safe in the server's shared data root.
/// Rejects path traversal, unsafe characters, and names owned by server storage.
pub fn validate_index_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(FlapjackError::InvalidQuery(
            "Index name must not be empty".to_string(),
        ));
    }
    if name.len() > MAX_INDEX_NAME_BYTES {
        return Err(FlapjackError::InvalidQuery(format!(
            "Index name exceeds maximum length of {} bytes",
            MAX_INDEX_NAME_BYTES
        )));
    }
    // Reject path traversal components
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err(FlapjackError::InvalidQuery(
            "Index name contains invalid characters (path traversal not allowed)".to_string(),
        ));
    }
    // Reject null bytes
    if name.contains('\0') {
        return Err(FlapjackError::InvalidQuery(
            "Index name contains null bytes".to_string(),
        ));
    }
    if publication::is_reserved_publication_namespace(Path::new(name)) {
        return Err(FlapjackError::InvalidQuery(
            "Index name is reserved publication namespace".to_string(),
        ));
    }
    // Internal state consistently uses dot/underscore prefixes. Reserving the
    // conventions, rather than today's individual names, prevents a future
    // subsystem from silently colliding with an already accepted index.
    if name == "."
        || name.starts_with('.')
        || name.starts_with('_')
        || SERVER_OWNED_DATA_ROOT_NAMES.contains(&name)
    {
        return Err(FlapjackError::InvalidQuery(
            "Index name is reserved for server storage".to_string(),
        ));
    }
    Ok(())
}

/// Multi-tenant index manager.
///
/// `IndexManager` owns a collection of [`Index`] instances (one per tenant),
/// handles lazy loading from disk, background write queues, facet caching,
/// oplog recovery, and query execution with synonyms/rules.
///
/// Create one with [`IndexManager::new`], which returns `Arc<IndexManager>`
/// (it is `Send + Sync` and designed to be shared).
///
/// # Examples
///
/// ```rust,no_run
/// use flapjack::IndexManager;
///
/// # fn main() -> flapjack::Result<()> {
/// let manager = IndexManager::new("./data");
/// manager.create_tenant("products")?;
/// let results = manager.search("products", "laptop", None, None, 10)?;
/// # Ok(())
/// # }
/// ```
pub struct IndexManager {
    self_weak: std::sync::Weak<IndexManager>,
    pub base_path: PathBuf,
    #[cfg(feature = "s3-snapshots")]
    pub(crate) ha_log: OnceLock<Arc<crate::index::ha_log::HaLog>>,
    #[cfg(feature = "s3-snapshots")]
    pub(crate) ha_replica_view_gate: OnceLock<std::sync::Mutex<()>>,
    #[cfg(feature = "s3-snapshots")]
    pub(crate) ha_replace_jobs: OnceLock<crate::index::ha_log::replace_job::ReplaceJobs>,
    #[cfg(feature = "s3-snapshots")]
    ha_record_snapshot_locks: OnceLock<DashMap<TenantId, Arc<std::sync::RwLock<()>>>>,
    node_id: String,
    pub(crate) loaded: DashMap<TenantId, Arc<Index>>,
    tenant_load_locks: DashMap<TenantId, Arc<std::sync::Mutex<()>>>,
    replication_apply_locks: DashMap<TenantId, Arc<tokio::sync::Mutex<()>>>,
    admission_stores: DashMap<TenantId, Arc<WriteAdmissionStore>>,
    pub(crate) write_queues: DashMap<TenantId, write::TenantWriteQueue>,
    pub(crate) write_task_handles: DashMap<TenantId, WriteTaskHandle>,
    pub(crate) oplogs: DashMap<TenantId, Arc<OpLog>>,
    tasks: Arc<DashMap<String, TaskInfo>>,
    task_retention: Arc<TaskRetention>,
    next_task_numeric_id: task_ids::TaskNumbers,
    task_queue: TaskQueue,
    settings_cache: DashMap<TenantId, Arc<IndexSettings>>,
    rules_cache: DashMap<TenantId, Arc<RuleStore>>,
    synonyms_cache: DashMap<TenantId, Arc<SynonymStore>>,
    pub facet_cache: super::FacetCacheMap,
    pub facet_cache_cap: std::sync::atomic::AtomicUsize,
    pub tag_budget: Arc<crate::index::tag_budget::TagBudget>,
    /// Vector indices per tenant, behind std::sync::RwLock (not tokio: search runs in
    /// spawn_blocking), in an Arc shared with the write queue (commit_batch auto-embeds).
    #[cfg(feature = "vector-search")]
    vector_indices:
        Arc<DashMap<TenantId, Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>>>,
    /// Optional dictionary manager for custom stopwords/plurals/compounds in the query pipeline.
    dictionary_manager: OnceLock<Arc<crate::dictionaries::manager::DictionaryManager>>,
    analytics_config: OnceLock<crate::analytics::AnalyticsConfig>,
    analytics_collector: OnceLock<Arc<crate::analytics::AnalyticsCollector>>,
    #[cfg(test)]
    fail_next_tenant_removal: AtomicBool,
    bulk_build_writer_config: BulkBuildWriterConfig,
    writer_budget: Arc<MemoryBudget>,
    deleted_names: deleted_names::DeletedNames,
    move_requests: std::sync::Mutex<lifecycle::MoveRequests>,
    claimed_names: dashmap::DashSet<TenantId>,
}

const DEFAULT_FACET_CACHE_CAP: usize = 500;

mod config;
#[cfg(any(test, feature = "test-support"))]
mod config_test_hooks;
mod deleted_names;
mod retired_indexes;
pub use {deleted_names::CreateCause, search_phases::BrowsePage};
mod oplog_append;
#[cfg(test)]
use oplog_append::is_immediately_committed_op;
pub use oplog_append::OpLogAppendReceipt;
mod lifecycle;
pub use lifecycle::{AcceptedMove, GuardedIndexCopy, MoveJob, MoveSignal, TenantQuiesce};
#[cfg(feature = "test-support")]
pub use lifecycle::{MoveTestAction, MoveTestPause, MoveTestStep};
pub mod publication;
mod publication_startup;
mod query;
mod ranking;
pub use ranking::UnbuiltRanks;
pub(crate) use ranking::{
    ranking_route, tagged_route, tagged_word, FastRankingComputer, GlobalRankingCollector,
    GlobalRankingPlan, RankingCollectionMode, RankingColumnsCache, Route, RouteRequest,
};
#[cfg(feature = "s3-snapshots")]
mod ha_recovery;
#[cfg(feature = "s3-snapshots")]
mod ha_tasks;
mod recovery;
mod search;
mod search_phases;
pub mod settings_tasks;
mod task_ids;
pub(crate) mod task_retention;
pub(crate) mod tokenization;
#[cfg(feature = "vector-search")]
mod vector;
mod write;
#[cfg(feature = "s3-snapshots")]
pub(crate) use write::HaReplayTask;

// Re-export sub-module items for use within the manager module
use task_retention::TaskRetention;
use {query::*, ranking::*, tokenization::*};

impl IndexManager {
    /// Create a new IndexManager with the given base directory.
    ///
    /// Each tenant's index will be stored in `{base_path}/{tenant_id}/`.
    pub fn new<P: AsRef<Path>>(base_path: P) -> Arc<Self> {
        Self::new_with_node_id(base_path, crate::index::configured_node_id())
    }

    /// Create a new IndexManager with an explicit node identifier for local oplog entries.
    pub fn new_with_node_id<P: AsRef<Path>, S: Into<String>>(
        base_path: P,
        node_id: S,
    ) -> Arc<Self> {
        Self::new_with_node_id_and_bulk_build_config(
            base_path,
            node_id,
            BulkBuildWriterConfig::default(),
        )
    }

    fn new_with_node_id_and_bulk_build_config<P: AsRef<Path>, S: Into<String>>(
        base_path: P,
        node_id: S,
        bulk_build_writer_config: BulkBuildWriterConfig,
    ) -> Arc<Self> {
        retired_indexes::sweep_at_startup(base_path.as_ref());
        Arc::new_cyclic(|weak| {
            let tasks = Arc::new(DashMap::new());
            let task_retention = Arc::new(TaskRetention::new());
            IndexManager {
                self_weak: weak.clone(),
                base_path: base_path.as_ref().to_path_buf(),
                #[cfg(feature = "s3-snapshots")]
                ha_log: OnceLock::new(),
                #[cfg(feature = "s3-snapshots")]
                ha_replica_view_gate: OnceLock::new(),
                #[cfg(feature = "s3-snapshots")]
                ha_replace_jobs: OnceLock::new(),
                #[cfg(feature = "s3-snapshots")]
                ha_record_snapshot_locks: OnceLock::new(),
                node_id: node_id.into(),
                loaded: DashMap::new(),
                tenant_load_locks: DashMap::new(),
                replication_apply_locks: DashMap::new(),
                admission_stores: DashMap::new(),
                write_queues: DashMap::new(),
                write_task_handles: DashMap::new(),
                oplogs: DashMap::new(),
                tasks: tasks.clone(),
                task_retention: Arc::clone(&task_retention),
                next_task_numeric_id: task_ids::TaskNumbers::new(current_epoch_millis()),
                task_queue: TaskQueue::new(weak.clone(), tasks, task_retention),
                settings_cache: DashMap::new(),
                rules_cache: DashMap::new(),
                synonyms_cache: DashMap::new(),
                facet_cache: Arc::new(DashMap::new()),
                facet_cache_cap: std::sync::atomic::AtomicUsize::new(DEFAULT_FACET_CACHE_CAP),
                tag_budget: Arc::new(crate::index::tag_budget::TagBudget::from_environment()),
                #[cfg(feature = "vector-search")]
                vector_indices: Arc::new(DashMap::new()),
                dictionary_manager: OnceLock::new(),
                analytics_config: OnceLock::new(),
                analytics_collector: OnceLock::new(),
                #[cfg(test)]
                fail_next_tenant_removal: AtomicBool::new(false),
                bulk_build_writer_config,
                writer_budget: crate::index::manager_writer_budget(),
                deleted_names: deleted_names::DeletedNames::new(),
                move_requests: Default::default(),
                claimed_names: Default::default(),
            }
        })
    }

    /// Create an IndexManager for bulk-build staging with bulk-only writer sizing.
    pub fn new_for_bulk_build<P: AsRef<Path>>(
        base_path: P,
        config: BulkBuildWriterConfig,
    ) -> Arc<Self> {
        Self::new_with_node_id_and_bulk_build_config(
            base_path,
            crate::index::configured_node_id(),
            config,
        )
    }

    pub(crate) fn write_queue_writer_buffer_size(&self) -> usize {
        self.bulk_build_writer_config.writer_buffer_size
    }

    /// Set the dictionary manager for custom stopwords/plurals/compounds support.
    /// Must be called after construction; can only be set once.
    pub fn set_dictionary_manager(&self, dm: Arc<crate::dictionaries::manager::DictionaryManager>) {
        let _ = self.dictionary_manager.set(dm);
    }

    /// Get the dictionary manager, if one has been set.
    pub fn dictionary_manager(
        &self,
    ) -> Option<&Arc<crate::dictionaries::manager::DictionaryManager>> {
        self.dictionary_manager.get()
    }

    /// Configure the canonical analytics artifact root used by publication operations.
    pub fn set_analytics_config(&self, config: crate::analytics::AnalyticsConfig) {
        let _ = self.analytics_config.set(config);
    }

    /// Bind the running analytics mutation owner to index lifecycle deletion.
    pub fn set_analytics_collector(&self, collector: Arc<crate::analytics::AnalyticsCollector>) {
        retired_indexes::sweep_root_at_startup(&collector.config().retired_index_deletions_dir());
        collector.bind_index_data_dir(self.base_path.clone());
        let _ = self.analytics_config.set(collector.config().clone());
        let _ = self.analytics_collector.set(collector);
    }

    pub(super) fn publication_analytics_config(&self) -> crate::analytics::AnalyticsConfig {
        self.analytics_config
            .get()
            .cloned()
            .unwrap_or_else(|| crate::analytics::AnalyticsConfig::for_data_dir(&self.base_path))
    }

    /// Get the oplog for a tenant (for external access)
    pub fn get_oplog(&self, tenant_id: &str) -> Option<Arc<OpLog>> {
        self.oplogs.get(tenant_id).map(|r| Arc::clone(&r))
    }

    /// Acquire and cache an oplog only when its stream already exists on disk.
    pub fn get_existing_oplog(&self, tenant_id: &str) -> Result<Option<Arc<OpLog>>> {
        validate_index_name(tenant_id)?;
        if let Some(oplog) = self.get_oplog(tenant_id) {
            return Ok(Some(oplog));
        }
        let oplog_dir = self.base_path.join(tenant_id).join("oplog");
        match std::fs::metadata(&oplog_dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(crate::error::FlapjackError::Io(format!(
                    "oplog path is not a directory: {}",
                    oplog_dir.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        self.acquire_oplog_result(tenant_id, true).map(Some)
    }

    /// Read the committed conflict version for one tenant object.
    pub fn get_object_version(
        &self,
        tenant_id: &str,
        object_id: &str,
    ) -> Result<Option<crate::index::version_store::VersionRecord>> {
        validate_index_name(tenant_id)?;
        crate::index::version_store::VersionStore::open(&self.base_path.join(tenant_id))?
            .get(object_id)
            .map_err(Into::into)
    }

    /// Serialize one tenant's replication comparison, effects, and durable acknowledgement.
    pub async fn lock_replication_apply(
        &self,
        tenant_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.replication_apply_locks
            .entry(tenant_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
            .lock_owned()
            .await
    }

    /// Arm one tenant's next write-queue commit to fail.
    ///
    /// This control exists only in explicit fault-injection builds.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_commit_for_test(&self, tenant_id: &str) -> impl Drop {
        crate::index::write_queue::fail_next_commit_for_test(tenant_id)
    }

    /// Arm one tenant's next write-queue finalization boundary to fail.
    ///
    /// This control exists only in explicit fault-injection builds.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_finalization_for_test(
        &self,
        tenant_id: &str,
        fault_point: crate::index::write_queue::FinalizationFaultPoint,
    ) -> impl Drop {
        crate::index::write_queue::fail_next_finalization_for_test(tenant_id, fault_point)
    }

    /// Arm the next taskless synced append immediately before its row sync.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_taskless_oplog_row_sync_for_test(&self, tenant_id: &str) -> impl Drop {
        crate::index::write_queue::fail_next_finalization_for_test(
            tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::BeforeTasklessOplogRowSync,
        )
    }

    /// Arm the next committed-sequence advance immediately before publication.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_committed_seq_publication_for_test(&self, tenant_id: &str) -> impl Drop {
        crate::index::write_queue::fail_next_finalization_for_test(
            tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::BeforeCommittedSeqPublication,
        )
    }

    /// Arm the next tenant write at the pre-Tantivy-commit boundary.
    ///
    /// This named test seam avoids exposing the internal finalization enum to
    /// fault-injection consumers outside the core crate.
    #[cfg(feature = "fault-injection")]
    pub fn fail_next_before_tantivy_commit_for_test(&self, tenant_id: &str) -> impl Drop {
        crate::index::write_queue::fail_next_finalization_for_test(
            tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::BeforeTantivyCommit,
        )
    }

    /// Pause selected tenants immediately before the Tantivy commit in fault-injection tests.
    #[cfg(feature = "fault-injection")]
    pub fn set_before_tantivy_commit_hook_for_test(
        &self,
        tenant_id: &str,
        hook: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> impl Drop {
        crate::index::write_queue::set_before_tantivy_commit_hook_for_test(tenant_id, hook)
    }

    /// Arm the existing compensation seam to fail a bounded number of times.
    ///
    /// This control exists only in explicit fault-injection builds.
    #[cfg(feature = "fault-injection")]
    pub fn fail_compensation_attempts_for_test(
        &self,
        tenant_id: &str,
        attempts: usize,
    ) -> impl Drop {
        crate::index::write_queue::fail_compensation_attempts_for_test(tenant_id, attempts)
    }

    /// Return the remaining injected compensation failures for one tenant.
    ///
    /// This control exists only in explicit fault-injection builds.
    #[cfg(feature = "fault-injection")]
    pub fn compensation_fault_attempts_remaining_for_test(&self, tenant_id: &str) -> usize {
        crate::index::write_queue::compensation_fault_attempts_remaining_for_test(tenant_id)
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskInfo> {
        self.tasks
            .get(task_id)
            .map(|task| task.clone())
            .or_else(|| self.saved_settings_task(task_id))
            .ok_or_else(|| FlapjackError::TaskNotFound(task_id.to_string()))
    }

    /// Count tasks in Enqueued or Processing state for a given tenant.
    pub fn pending_task_count(&self, tenant_id: &str) -> usize {
        let prefix = format!("task_{}_", tenant_id);
        self.tasks
            .iter()
            .filter(|entry| {
                entry.key().starts_with(&prefix) && !Self::is_task_terminal(&entry.value().status)
            })
            .count()
    }

    /// Wait until all pending write tasks have completed, up to `timeout`.
    /// Returns `true` if all tasks finished, `false` if the timeout was reached.
    pub async fn wait_for_pending_tasks(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let has_pending = self
                .tasks
                .iter()
                .any(|entry| !Self::is_task_terminal(&entry.value().status));
            if !has_pending {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
    }

    /// Remove the oldest tasks for a tenant when the count exceeds `max_tasks`. Tasks
    /// are sorted by creation time; both the string task ID and numeric ID alias are removed.
    pub fn evict_old_tasks(&self, tenant_id: &str, max_tasks: usize) {
        self.task_retention.trim(&self.tasks, tenant_id, max_tasks);
    }

    /// Return a tenant's `Arc<Index>`, loading from disk if not cached. Acquires a
    /// per-tenant mutex to serialize recovery (oplog replay, vector index load) so
    /// concurrent requests do not double-replay.
    pub fn get_or_load(&self, tenant_id: &str) -> Result<Arc<Index>> {
        validate_index_name(tenant_id)?;
        #[cfg(feature = "s3-snapshots")]
        self.check_ha_read_health(tenant_id)?;
        if let Some(index) = self.loaded.get(tenant_id) {
            return Ok(Arc::clone(&index));
        }

        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            if let Some(primary) = self.ha_replica_primary(tenant_id)? {
                return self.get_or_load(&primary);
            }
        }

        // A missing tenant has no recovery state to serialize. Reject it before
        // allocating a per-name mutex so arbitrary lookup names cannot become
        // permanent registry entries; a publication's rename gap is waited out.
        // A concurrent create may make this one request observe NotFound; its
        // retry will take the normal locked path.
        let path = self.base_path.join(tenant_id);
        let Some(load_lock) = self.load_lock_if_present(tenant_id) else {
            return Err(FlapjackError::TenantNotFound(tenant_id.to_string()));
        };

        // Recovery mutates on-disk state and acquires a writer; only one thread
        // may initialize a tenant at a time or concurrent startup/search requests
        // can replay the same oplog twice and trip Tantivy's writer lock.
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "index-before-load-lock");
        let _guard = load_lock.lock().map_err(|_| {
            FlapjackError::Tantivy(format!("tenant load lock poisoned for '{}'", tenant_id))
        })?;
        #[cfg(any(test, feature = "test-support"))]
        let _probe = self.probe_load_lock_for_test(tenant_id, "index");
        if !path.exists() {
            return Err(FlapjackError::TenantNotFound(tenant_id.to_string()));
        }
        if let Some(index) = self.loaded.get(tenant_id) {
            return Ok(Arc::clone(&index));
        }

        let participation = self.reserve_runtime_load(tenant_id);
        if let Some(index) = self.adopt_live_write_queue_index(tenant_id, participation.as_ref()) {
            return Ok(index);
        }
        let index_languages = Self::read_index_languages(&path);
        let indexed_separators = Self::read_indexed_separators(&path);
        let keep_diacritics_on_characters = Self::read_keep_diacritics_on_characters(&path);
        let custom_normalization = Self::read_custom_normalization(&path);
        let index = match Index::open_with_languages_indexed_separators_and_keep_diacritics(
            &path,
            Arc::clone(&self.writer_budget),
            &index_languages,
            &indexed_separators,
            &keep_diacritics_on_characters,
            &custom_normalization,
        ) {
            Ok(idx) => Arc::new(idx),
            Err(e) => {
                let oplog_dir = path.join("oplog");
                if participation.is_some() && oplog_dir.exists() {
                    tracing::warn!("[RECOVERY {}] Index::open failed ({}), but oplog exists — creating fresh index for replay", tenant_id, e);
                    if path.join("committed_seq").exists() {
                        tracing::info!(
                            "[RECOVERY {tenant_id}] Resetting committed_seq to 0 for full replay"
                        );
                        let _ = write_committed_seq(&path, 0);
                    }
                    // The log rebuilds only the records it retains; drop the rest's vectors.
                    Self::remove_persisted_vectors(&path)?;
                    let schema = crate::index::schema::Schema::builder().build();
                    Arc::new(
                        Index::create_with_languages_indexed_separators_and_keep_diacritics(
                            &path,
                            schema,
                            Arc::clone(&self.writer_budget),
                            &index_languages,
                            &indexed_separators,
                            &keep_diacritics_on_characters,
                            &custom_normalization,
                        )?,
                    )
                } else {
                    return Err(e);
                }
            }
        };
        if participation.is_some() {
            self.recover_from_oplog(tenant_id, &index, &path)?;
            #[cfg(feature = "s3-snapshots")]
            if self.ha_log().is_some() {
                self.reconcile_ha_replica_views(tenant_id)?;
            }
        }
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "index");
        self.publish_loaded_runtime_state_if_unfenced(tenant_id, index, participation.as_ref())
    }

    fn reserve_runtime_load(
        &self,
        tenant_id: &str,
    ) -> Option<publication::PublicationUnfencedOperation> {
        let target = publication::PublicationTarget::new(tenant_id).ok()?;
        publication::reserve_unfenced_publication_operation(&self.base_path, &target)
    }

    /// The number of loaded indexes, for monitoring and debugging.
    pub fn loaded_count(&self) -> usize {
        self.loaded.len()
    }

    /// Remove writer-local control artifacts that must not enter publication manifests.
    pub fn scrub_transient_runtime_artifacts(&self, tenant_id: &str) -> Result<()> {
        validate_index_name(tenant_id)?;
        let pause_artifact = crate::index::write_queue::backpressure::pause_artifact_path(
            &self.base_path,
            tenant_id,
        );
        match std::fs::remove_file(&pause_artifact) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Load durable index metadata for a tenant without requiring the full index to be loaded.
    /// Returns `None` if metadata file doesn't exist (pre-metadata indexes).
    pub fn tenant_metadata(
        &self,
        tenant_id: &str,
    ) -> Option<crate::index::index_metadata::IndexMetadata> {
        validate_index_name(tenant_id).ok()?;
        let path = self.base_path.join(tenant_id);
        crate::index::index_metadata::IndexMetadata::load(&path)
            .ok()
            .flatten()
    }

    /// Return the IDs of all currently loaded tenants.
    ///
    /// Needed by the metrics handler since `loaded` is `pub(crate)`.
    pub fn loaded_tenant_ids(&self) -> Vec<String> {
        self.loaded
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Return (tenant_id, current_oplog_seq) pairs for all tenants with a loaded oplog.
    ///
    /// Uses `get_oplog()` (not `get_or_create_oplog()`) to avoid side effects.
    pub fn all_tenant_oplog_seqs(&self) -> Vec<(String, u64)> {
        self.loaded
            .iter()
            .filter_map(|entry| {
                let tid = entry.key().clone();
                self.get_oplog(&tid).map(|oplog| (tid, oplog.current_seq()))
            })
            .collect()
    }

    /// Return disk usage in bytes for every loaded tenant.
    pub fn all_tenant_storage(&self) -> Vec<(String, u64)> {
        self.loaded
            .iter()
            .map(|entry| {
                let tid = entry.key().clone();
                let bytes = self.tenant_storage_bytes(&tid);
                (tid, bytes)
            })
            .collect()
    }

    /// Return the tenant's `OpLog`, creating and caching it on first access. Opens the
    /// oplog directory under the tenant path with the configured node ID.
    pub fn get_or_create_oplog(&self, tenant_id: &str) -> Option<Arc<OpLog>> {
        match self.get_or_create_oplog_result(tenant_id) {
            Ok(oplog) => Some(oplog),
            Err(error) => {
                tracing::error!("[OPLOG {}] open failed: {}", tenant_id, error);
                None
            }
        }
    }

    /// TODO: Document IndexManager.get_or_create_oplog_result.
    pub(crate) fn get_or_create_oplog_result(&self, tenant_id: &str) -> Result<Arc<OpLog>> {
        self.acquire_oplog_result(tenant_id, false)
    }

    fn has_physical_index(&self, tenant_id: &str) -> bool {
        self.base_path.join(tenant_id).join("meta.json").is_file()
    }

    /// Retrieve a single document by object ID via a Tantivy term query. Returns
    /// `None` if no document matches.
    pub fn get_document(&self, tenant_id: &str, object_id: &str) -> Result<Option<Document>> {
        let index = self.get_or_load(tenant_id)?;
        let reader = index.reader();
        let searcher = reader.searcher();
        let schema = index.inner().schema();

        let id_field = schema
            .get_field("_id")
            .map_err(|_| FlapjackError::FieldNotFound("_id".to_string()))?;

        let term = tantivy::Term::from_field_text(id_field, object_id);
        let term_query =
            tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);

        let top_docs = searcher.search(
            &term_query,
            &tantivy::collector::TopDocs::with_limit(1).order_by_score(),
        )?;

        if top_docs.is_empty() {
            return Ok(None);
        }

        let doc_address = top_docs[0].1;
        let retrieved_doc = searcher.doc(doc_address)?;

        let document =
            index
                .converter()
                .from_tantivy(retrieved_doc, &schema, object_id.to_string())?;
        Ok(Some(document))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

impl Drop for IndexManager {
    /// Abort all background write tasks when the manager is dropped.
    ///
    /// Without this, dropping a JoinHandle in tokio detaches the task (does not
    /// cancel it). Detached tasks continue running in the tokio runtime even after
    /// the IndexManager is gone, holding file handles briefly. Under parallel
    /// test loads this causes races with other tests that access the same runtime.
    ///
    /// In production the server always calls `graceful_shutdown()` before dropping,
    /// which drains writes cleanly. This abort-on-drop is a safety net for tests
    /// and unexpected drops.
    fn drop(&mut self) {
        let handles: Vec<_> = self
            .write_task_handles
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (tenant_id, _) in &handles {
            drop(self.write_queues.remove(tenant_id));
        }
        for (_, handle) in &handles {
            handle.abort();
        }
        for (tenant_id, handle) in handles {
            handle.wait_for_shutdown_after_cancellation(tenant_id);
        }
    }
}
