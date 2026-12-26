//! Stub summary for engine/src/index/manager/publication/executor.rs.
use super::digest::{tenant_tree_digest, TreeDigestVersion};
#[cfg(test)]
use super::fault::CheckpointFaultHook;
#[cfg(any(test, feature = "test-support"))]
use super::fault::PublicationFaultHook;
#[cfg(feature = "test-support")]
use super::fault::{ActionAtCheckpoint, PanicAtCheckpoint};
use super::fault::{PublicationFaultPoint, PublicationIo};
use super::fsops::reject_symlinked_managed_path_components;
use super::load_lock::with_live_name_held;
use super::{
    artifact_policy_table, classify_external_relative_path, invalid_publication,
    read_strict_committed_seq, relative_path_evidence, validate_relative_path, ArtifactDisposition,
    ContentDigest, CrawlerPublicationAdmission, CrawlerPublicationCompletion, CrawlerRunStore,
    ExternalArtifactRoot, PublicationDisposition, PublicationEvent, PublicationFenceEvidence,
    PublicationGenerationEvidence, PublicationJournal, PublicationPaths, PublicationPhase,
    PublicationTarget, PublicationTransactionId, Result, TantivyManagedInventory,
};
use crate::analytics::config::{AnalyticsConfig, AnalyticsTargetArtifactPaths};
use crate::query_suggestions::config::{QsConfigStore, QsTargetArtifactPaths};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Filesystem phase reached by a caller-populated publication activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreStagedActivationStage {
    Prepare,
    BackupTarget,
    PromoteStaging,
}

/// Typed activation failure used by adapters that preserve stable step tags.
#[derive(Debug)]
pub struct PreStagedActivationError {
    stage: PreStagedActivationStage,
    source: crate::error::FlapjackError,
}

/// How an activation may treat whatever already occupies the publication target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivationMode {
    /// Replace any existing target tree, backing it up first so rollback can restore it.
    Replace,
    /// Publish only into a target name held by the target-scoped publication fence,
    /// refusing a target that already exists rather than replacing it.
    CreateOnly,
}

struct ActivationContext<'a> {
    io: &'a PublicationIo<'a>,
    stage: &'a std::cell::Cell<PreStagedActivationStage>,
    mode: ActivationMode,
    // Caller-supplied ADR 0008 fence evidence attached to the prepared journal.
    // It lives here alongside the other run-scoped activation state (`io`,
    // `stage`, `mode`) that `activate_publication_inner` threads through.
    fence_evidence: Option<PublicationFenceEvidence>,
    crawler_admission: Option<CrawlerPublicationAdmission>,
}

impl PreStagedActivationError {
    pub fn stage(&self) -> PreStagedActivationStage {
        self.stage
    }
}

impl fmt::Display for PreStagedActivationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for PreStagedActivationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Core-owned handle for a caller-populated publication staging tree.
pub struct PreStagedPublication {
    paths: PublicationPaths,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    generation: PublicationGenerationEvidence,
    crawler_admission: Option<CrawlerPublicationAdmission>,
}

/// Remove an unjournaled transaction namespace for recovery code that only has
/// durable metadata, not the original `PreStagedPublication` handle.
pub fn abort_unjournaled_publication(
    base: &Path,
    target: PublicationTarget,
    transaction_id: &PublicationTransactionId,
) -> Result<()> {
    let paths = PublicationPaths::new(base, &target, transaction_id);
    if paths.journal.exists() {
        return Err(invalid_publication(
            "cannot abort a journaled publication transaction",
        ));
    }
    discard_transaction_namespace(&paths)
}

impl PreStagedPublication {
    /// Prepare a snapshot after the scanner reported a vacant destination.
    /// Freshness is re-established by atomic namespace ownership under the
    /// epoch owner, never inferred from the caller's earlier observation.
    pub fn prepare_for_vacant_target(base: &Path, target: PublicationTarget) -> Result<Self> {
        super::epoch::initialize_vacant_target_epoch(base, &target)
            .map_err(|error| invalid_publication(error.to_string()))?;
        Self::prepare(base, target)
    }

    /// Allocate an exclusive transaction namespace before the caller extracts content.
    pub fn prepare(base: &Path, target: PublicationTarget) -> Result<Self> {
        Self::prepare_with_intent(base, target, |_, _| Ok(()))
    }

    /// Persist caller recovery ownership before allocating any transaction
    /// directory. A failed intent leaves no namespace for startup to discover.
    pub fn prepare_with_intent(
        base: &Path,
        target: PublicationTarget,
        record_intent: impl FnOnce(&PublicationTarget, &PublicationTransactionId) -> Result<()>,
    ) -> Result<Self> {
        let transaction_id = PublicationTransactionId::new(format!(
            "{}{}",
            super::SNAPSHOT_TRANSACTION_PREFIX,
            uuid::Uuid::new_v4().simple()
        ))?;
        record_intent(&target, &transaction_id)?;
        Self::prepare_with_transaction_id(base, target, transaction_id)
    }

    /// Allow a replayable settings task to record ownership before allocating
    /// its staging namespace. Activation and repair retain their usual owner.
    pub(crate) fn prepare_with_transaction_id(
        base: &Path,
        target: PublicationTarget,
        transaction_id: PublicationTransactionId,
    ) -> Result<Self> {
        let generation = PublicationGenerationEvidence::new(format!(
            "{}{}",
            super::SNAPSHOT_TRANSACTION_PREFIX,
            uuid::Uuid::new_v4().simple()
        ))?;
        let paths = PublicationPaths::new(base, &target, &transaction_id);
        let namespace = paths.staging.parent().ok_or_else(|| {
            invalid_publication("publication staging path has no transaction namespace")
        })?;
        reject_symlinked_managed_path_components(base, namespace, "publication transaction")?;
        fs::create_dir_all(namespace.parent().ok_or_else(|| {
            invalid_publication("publication transaction namespace has no parent")
        })?)?;
        fs::create_dir(namespace)?;
        Ok(Self {
            paths,
            target,
            transaction_id,
            generation,
            crawler_admission: None,
        })
    }

    /// Paths the caller may use to populate and validate the staging tree.
    pub fn paths(&self) -> &PublicationPaths {
        &self.paths
    }

    pub fn transaction_id(&self) -> &PublicationTransactionId {
        &self.transaction_id
    }

    pub fn generation(&self) -> &PublicationGenerationEvidence {
        &self.generation
    }

    /// Bind crawler success only after the durable run owner has rechecked
    /// start/digest/replay/cancel/terminal state under its exclusion lock. The
    /// guard is held through commit or rollback, and the deadline is rechecked
    /// immediately before any target effect.
    pub fn with_crawler_completion(
        mut self,
        store: &CrawlerRunStore,
        completion: CrawlerPublicationCompletion,
        deadline: Instant,
    ) -> Result<Self> {
        if self.crawler_admission.is_some() {
            return Err(invalid_publication(
                "crawler completion is already bound to publication",
            ));
        }
        let admission = match store.admit_publication(completion, deadline) {
            Ok(admission) => admission,
            Err(error) => {
                let _ = discard_transaction_namespace(&self.paths);
                return Err(error);
            }
        };
        let publication_base = self
            .paths
            .target
            .parent()
            .ok_or_else(|| invalid_publication("publication target has no base"))?;
        if publication_base != admission.base.as_path() {
            drop(admission);
            let _ = discard_transaction_namespace(&self.paths);
            return Err(invalid_publication(
                "crawler run store and publication base disagree",
            ));
        }
        self.crawler_admission = Some(admission);
        Ok(self)
    }

    /// Remove only this transaction when no durable journal has been written.
    pub fn abort(self) -> Result<()> {
        if self.paths.journal.exists() {
            return Err(invalid_publication(
                "cannot abort a journaled publication transaction",
            ));
        }
        discard_transaction_namespace(&self.paths)
    }

    /// Activate the validated staging tree with the snapshot sidecar policy,
    /// replacing any tree that already occupies the target.
    pub fn activate(self) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        #[cfg(test)]
        if let Some(hook) = self
            .paths
            .target
            .parent()
            .and_then(super::fault::publication_hook_for_test)
        {
            return self.activate_with_faults_for_test(&*hook);
        }
        self.activate_with_mode(ActivationMode::Replace)
    }

    /// Activate the validated staging tree only if the target name is still free.
    ///
    /// Unlike [`PreStagedPublication::activate`], this never replaces an existing
    /// target: it holds the existing target-scoped publication fence or fails with
    /// [`crate::error::FlapjackError::IndexAlreadyExists`], leaving whatever is
    /// already published there untouched. The fence lives in the existing
    /// publication control namespace, so concurrent observers never see an
    /// empty target and exactly one create-only activation can win a name race.
    pub fn activate_create_only(
        self,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        self.activate_with_mode_and_fence(ActivationMode::CreateOnly, None)
    }

    pub(crate) fn activate_with_fence(
        self,
        fence_evidence: PublicationFenceEvidence,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        self.activate_with_mode_and_fence(ActivationMode::Replace, Some(fence_evidence))
    }

    /// TODO: Document PreStagedPublication.activate_with_mode.
    fn activate_with_mode(
        self,
        mode: ActivationMode,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        self.activate_with_mode_and_fence(mode, None)
    }

    fn activate_with_mode_and_fence(
        self,
        mode: ActivationMode,
        fence_evidence: Option<PublicationFenceEvidence>,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let io = PublicationIo::production();
        self.activate_with_mode_fence_and_io(mode, fence_evidence, &io)
    }

    fn activate_with_mode_fence_and_io(
        self,
        mode: ActivationMode,
        fence_evidence: Option<PublicationFenceEvidence>,
        io: &PublicationIo<'_>,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        // The inventory is collected before the create-only fence because the
        // fence is outside the target tree and therefore cannot affect its digest.
        let inventory = TantivyManagedInventory::from_existing_trees([
            self.paths.target.as_path(),
            self.paths.staging.as_path(),
            self.paths.backup.as_path(),
        ])
        .map_err(|source| PreStagedActivationError {
            stage: PreStagedActivationStage::Prepare,
            source,
        })?;
        let _create_only_fence = if mode == ActivationMode::CreateOnly {
            let publication_base =
                self.paths
                    .target
                    .parent()
                    .ok_or_else(|| PreStagedActivationError {
                        stage: PreStagedActivationStage::Prepare,
                        source: invalid_publication("publication target has no base"),
                    })?;
            let fence = super::fence_publication_admission(publication_base, &self.target)
                .map_err(|error| PreStagedActivationError {
                    stage: PreStagedActivationStage::Prepare,
                    source: crate::error::FlapjackError::Io(format!(
                        "create-only publication fence failed: {error}"
                    )),
                })?;
            if self.paths.target.exists() {
                discard_transaction_namespace(&self.paths).map_err(|source| {
                    PreStagedActivationError {
                        stage: PreStagedActivationStage::Prepare,
                        source,
                    }
                })?;
                return Err(PreStagedActivationError {
                    stage: PreStagedActivationStage::Prepare,
                    source: crate::error::FlapjackError::IndexAlreadyExists(
                        self.target.as_str().to_string(),
                    ),
                });
            }
            Some(fence)
        } else {
            None
        };
        let stage = std::cell::Cell::new(PreStagedActivationStage::Prepare);
        activate_publication_inner(
            PublicationActivationInputs {
                paths: &self.paths,
                target: self.target,
                transaction_id: self.transaction_id,
                generation: self.generation,
                manifest: PublicationArtifactManifest::default(),
                inventory: &inventory,
            },
            ActivationContext {
                io,
                stage: &stage,
                mode,
                fence_evidence,
                crawler_admission: self.crawler_admission,
            },
        )
        .map_err(|source| PreStagedActivationError {
            stage: stage.get(),
            source,
        })
    }

    #[cfg(feature = "test-support")]
    pub fn activate_with_fence_and_checkpoint_panic_for_test_support(
        self,
        fence_evidence: PublicationFenceEvidence,
        fault: PublicationFaultPoint,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let faults = PanicAtCheckpoint::new(fault);
        let io = PublicationIo::with_faults(&faults);
        self.activate_with_mode_fence_and_io(ActivationMode::Replace, Some(fence_evidence), &io)
    }

    /// TODO: Document PreStagedPublication.activate_with_fault_for_test.
    #[cfg(test)]
    pub(crate) fn activate_with_fault_for_test(
        self,
        fault: PublicationFaultPoint,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let inventory = TantivyManagedInventory::from_existing_trees([
            self.paths.target.as_path(),
            self.paths.staging.as_path(),
            self.paths.backup.as_path(),
        ])
        .map_err(|source| PreStagedActivationError {
            stage: PreStagedActivationStage::Prepare,
            source,
        })?;
        let stage = std::cell::Cell::new(PreStagedActivationStage::Prepare);
        let faults = CheckpointFaultHook::new(fault);
        let io = PublicationIo::with_faults(&faults);
        activate_publication_inner(
            PublicationActivationInputs {
                paths: &self.paths,
                target: self.target,
                transaction_id: self.transaction_id,
                generation: self.generation,
                manifest: PublicationArtifactManifest::default(),
                inventory: &inventory,
            },
            ActivationContext {
                io: &io,
                stage: &stage,
                mode: ActivationMode::Replace,
                fence_evidence: None,
                crawler_admission: self.crawler_admission,
            },
        )
        .map_err(|source| PreStagedActivationError {
            stage: stage.get(),
            source,
        })
    }

    #[cfg(test)]
    pub(crate) fn activate_with_fence_and_faults_for_test(
        self,
        fence: PublicationFenceEvidence,
        faults: &dyn PublicationFaultHook,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let io = PublicationIo::with_faults(faults);
        self.activate_with_mode_fence_and_io(ActivationMode::Replace, Some(fence), &io)
    }

    #[cfg(test)]
    pub(crate) fn activate_with_faults_for_test(
        self,
        faults: &dyn PublicationFaultHook,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let io = PublicationIo::with_faults(faults);
        self.activate_with_mode_fence_and_io(ActivationMode::Replace, None, &io)
    }

    #[cfg(test)]
    pub(crate) fn activate_create_only_with_faults_for_test(
        self,
        faults: &dyn PublicationFaultHook,
    ) -> std::result::Result<PublicationJournal, PreStagedActivationError> {
        let io = PublicationIo::with_faults(faults);
        self.activate_with_mode_fence_and_io(ActivationMode::CreateOnly, None, &io)
    }
}

/// Remove a transaction's namespace. Only sound while no journal is durable.
fn discard_transaction_namespace(paths: &PublicationPaths) -> Result<()> {
    let namespace = transaction_namespace(paths)?;
    if namespace.exists() {
        fs::remove_dir_all(namespace)?;
    }
    Ok(())
}

/// Runtime root selector for journaled publication artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationArtifactRoot {
    QuerySuggestions,
    Analytics,
}

/// Canonical manifest entry for one publication-managed external artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationArtifactManifestEntry {
    pub policy_key: String,
    pub root: PublicationArtifactRoot,
    pub original_relative_path: PathBuf,
    pub promoted_relative_path: PathBuf,
    pub original_digest: Option<ContentDigest>,
    pub promoted_digest: Option<ContentDigest>,
    #[serde(skip, default)]
    root_path: PathBuf,
}

impl PublicationArtifactManifestEntry {
    /// Build a journaled external-artifact manifest entry.
    pub fn journaled(
        policy_key: impl Into<String>,
        root: PublicationArtifactRoot,
        original_relative_path: PathBuf,
        promoted_relative_path: PathBuf,
        root_path: PathBuf,
    ) -> Self {
        Self {
            policy_key: policy_key.into(),
            root,
            original_relative_path,
            promoted_relative_path,
            original_digest: None,
            promoted_digest: None,
            root_path,
        }
    }
}

/// Canonical manifest for all publication-owned external artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationArtifactManifest {
    pub entries: Vec<PublicationArtifactManifestEntry>,
}

/// Owner-resolved source, destination, and transaction-local sidecars for a move.
pub struct PublicationArtifactPlan {
    source_query_suggestions: QsTargetArtifactPaths,
    staged_query_suggestions: QsTargetArtifactPaths,
    source_analytics: AnalyticsTargetArtifactPaths,
    staged_analytics: AnalyticsTargetArtifactPaths,
    manifest: PublicationArtifactManifest,
}

impl PublicationArtifactPlan {
    /// Resolve all target-keyed artifacts through their canonical path owners.
    pub fn for_move(
        base: &Path,
        analytics: &AnalyticsConfig,
        source: &str,
        target: &PublicationTarget,
        transaction: &PublicationTransactionId,
    ) -> Result<Self> {
        let query_suggestions = QsConfigStore::new(base);
        let source_query_suggestions = query_suggestions.target_artifact_paths(source)?;
        let staging_key = publication_staging_key(transaction);
        let staged_query_suggestions = query_suggestions.target_artifact_paths(&staging_key)?;
        let source_analytics = analytics.target_artifact_paths(source);
        let staged_analytics = analytics.target_artifact_paths(&staging_key);
        let manifest = resolved_move_manifest(base, analytics, target, transaction)?;
        Ok(Self {
            source_query_suggestions,
            staged_query_suggestions,
            source_analytics,
            staged_analytics,
            manifest,
        })
    }

    /// Durably copy source artifacts into transaction-local promoted paths.
    pub fn stage(&self) -> Result<()> {
        let io = PublicationIo::production();
        let result = stage_query_suggestions(
            &self.source_query_suggestions,
            &self.staged_query_suggestions,
            &io,
        )
        .and_then(|()| {
            stage_artifact_copy(
                &self.source_analytics.index_root,
                &self.staged_analytics.index_root,
                &io,
            )
        });
        if result.is_err() {
            let _ = self.remove_staged(&io);
        }
        result
    }

    /// Remove the original source-keyed artifacts after durable commit.
    pub fn remove_source(&self) -> Result<()> {
        let io = PublicationIo::production();
        remove_query_suggestions(&self.source_query_suggestions, &io)?;
        io.remove_if_exists(&self.source_analytics.index_root)
    }

    pub fn manifest(&self) -> PublicationArtifactManifest {
        self.manifest.clone()
    }

    fn remove_staged(&self, io: &PublicationIo<'_>) -> Result<()> {
        remove_query_suggestions(&self.staged_query_suggestions, io)?;
        io.remove_if_exists(&self.staged_analytics.index_root)
    }
}

impl PublicationArtifactManifest {
    /// Validate and sort a caller-resolved publication artifact manifest.
    pub fn new(
        entries: impl IntoIterator<Item = PublicationArtifactManifestEntry>,
    ) -> Result<Self> {
        let mut entries: Vec<_> = entries.into_iter().collect();
        entries.sort_by(|left, right| {
            (
                left.root,
                &left.original_relative_path,
                &left.promoted_relative_path,
                &left.policy_key,
            )
                .cmp(&(
                    right.root,
                    &right.original_relative_path,
                    &right.promoted_relative_path,
                    &right.policy_key,
                ))
        });
        validate_manifest_entries(&entries)?;
        Ok(Self { entries })
    }

    /// Build a manifest from the existing owner-resolved sidecar artifact paths.
    pub fn from_resolved_artifacts(
        query_suggestions: Option<(QsTargetArtifactPaths, QsTargetArtifactPaths)>,
        analytics: Option<(AnalyticsTargetArtifactPaths, AnalyticsTargetArtifactPaths)>,
    ) -> Result<Self> {
        let mut entries = Vec::new();
        if let Some((original, promoted)) = query_suggestions {
            entries.extend(query_suggestions_manifest_entries(original, promoted)?);
        }
        if let Some((original, promoted)) = analytics {
            entries.push(analytics_manifest_entry(original, promoted)?);
        }
        Self::new(entries)
    }

    pub(super) fn same_layout_as(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(left, right)| {
                    left.policy_key == right.policy_key
                        && left.root == right.root
                        && left.original_relative_path == right.original_relative_path
                        && left.promoted_relative_path == right.promoted_relative_path
                })
    }

    /// Restore runtime roots for a persisted move manifest through canonical path owners.
    pub fn resolve_for_repair(
        base: &Path,
        analytics: &AnalyticsConfig,
        target: &PublicationTarget,
        transaction: &PublicationTransactionId,
        persisted: &Self,
    ) -> Result<Self> {
        if persisted.entries.is_empty() {
            return Ok(Self::default());
        }
        let resolved = resolved_move_manifest(base, analytics, target, transaction)?;
        if !persisted.same_layout_as(&resolved) {
            return Err(invalid_publication(
                "persisted artifact manifest does not match canonical target paths",
            ));
        }
        Ok(resolved)
    }
}

/// TODO: Document resolved_move_manifest.
fn resolved_move_manifest(
    base: &Path,
    analytics: &AnalyticsConfig,
    target: &PublicationTarget,
    transaction: &PublicationTransactionId,
) -> Result<PublicationArtifactManifest> {
    let query_suggestions = QsConfigStore::new(base);
    let staging_key = publication_staging_key(transaction);
    PublicationArtifactManifest::from_resolved_artifacts(
        Some((
            query_suggestions.target_artifact_paths(target.as_str())?,
            query_suggestions.target_artifact_paths(&staging_key)?,
        )),
        Some((
            analytics.target_artifact_paths(target.as_str()),
            analytics.target_artifact_paths(&staging_key),
        )),
    )
}

fn publication_staging_key(transaction: &PublicationTransactionId) -> String {
    format!("publication_{}", transaction.as_str())
}

/// The stable inputs every publication activation entry point needs: the on-disk
/// paths, the target, the transaction id, generation evidence, the artifact
/// manifest, and the managed inventory. Grouping them keeps every activation
/// wrapper within the parameter limit and stops the four same-typed owned values
/// (`target`/`transaction_id`/`generation`/`manifest`) from being transposed at a
/// call site.
pub struct PublicationActivationInputs<'a> {
    pub paths: &'a PublicationPaths,
    pub target: PublicationTarget,
    pub transaction_id: PublicationTransactionId,
    pub generation: PublicationGenerationEvidence,
    pub manifest: PublicationArtifactManifest,
    pub inventory: &'a TantivyManagedInventory,
}

/// Execute one crash-safe staged publication using production filesystem
/// behavior, recording no fence evidence. This is the no-fence convenience over
/// [`activate_publication_with_fence`]; both share the one activation owner and
/// promotion path.
pub fn activate_publication(inputs: PublicationActivationInputs<'_>) -> Result<PublicationJournal> {
    activate_publication_with_fence(inputs, None)
}

/// Execute one crash-safe staged publication, durably recording ADR 0008 fence
/// evidence in the prepared and committed journals. It reuses the same single
/// activation owner and promotion path as [`activate_publication`], only threading
/// caller-supplied `Option<PublicationFenceEvidence>` through to the journal.
pub fn activate_publication_with_fence(
    inputs: PublicationActivationInputs<'_>,
    fence_evidence: Option<PublicationFenceEvidence>,
) -> Result<PublicationJournal> {
    let io = PublicationIo::production();
    let stage = std::cell::Cell::new(PreStagedActivationStage::Prepare);
    activate_publication_inner(
        inputs,
        ActivationContext {
            io: &io,
            stage: &stage,
            mode: ActivationMode::Replace,
            fence_evidence,
            crawler_admission: None,
        },
    )
}

/// Simulate process loss at one checkpoint of a lifecycle activation: the
/// panic leaves the disk exactly as a crash at that point would.
#[cfg(feature = "test-support")]
pub fn activate_publication_with_checkpoint_panic_for_test_support(
    inputs: PublicationActivationInputs<'_>,
    fence_evidence: Option<PublicationFenceEvidence>,
    fault: PublicationFaultPoint,
) -> Result<PublicationJournal> {
    activate_publication_with_hook_for_test_support(
        inputs,
        fence_evidence,
        &PanicAtCheckpoint::new(fault),
    )
}

/// Run a test's action when a lifecycle activation reaches `point` (for
/// example, hold it between its two renames), then go on unchanged.
#[cfg(feature = "test-support")]
pub fn activate_publication_with_checkpoint_action_for_test_support(
    inputs: PublicationActivationInputs<'_>,
    fence_evidence: Option<PublicationFenceEvidence>,
    point: PublicationFaultPoint,
    action: std::sync::Arc<dyn Fn() + Send + Sync>,
) -> Result<PublicationJournal> {
    activate_publication_with_hook_for_test_support(
        inputs,
        fence_evidence,
        &ActionAtCheckpoint::new(point, action),
    )
}

#[cfg(feature = "test-support")]
fn activate_publication_with_hook_for_test_support(
    inputs: PublicationActivationInputs<'_>,
    fence_evidence: Option<PublicationFenceEvidence>,
    hook: &dyn PublicationFaultHook,
) -> Result<PublicationJournal> {
    let io = PublicationIo::with_faults(hook);
    let stage = std::cell::Cell::new(PreStagedActivationStage::Prepare);
    activate_publication_inner(
        inputs,
        ActivationContext {
            io: &io,
            stage: &stage,
            mode: ActivationMode::Replace,
            fence_evidence,
            crawler_admission: None,
        },
    )
}

/// Execute one activation under a single injected fault point. Delegates to
/// [`activate_publication_with_faults_for_test`] with a checkpoint hook built from
/// `fault`.
#[cfg(test)]
pub(crate) fn activate_publication_for_test(
    inputs: PublicationActivationInputs<'_>,
    fault: PublicationFaultPoint,
) -> Result<PublicationJournal> {
    let faults = CheckpointFaultHook::new(fault);
    activate_publication_with_faults_for_test(inputs, &faults)
}

/// Execute one activation under a recorded fault script, recording no fence
/// evidence. This is the no-fence convenience over
/// [`activate_publication_with_fence_and_faults_for_test`].
#[cfg(test)]
pub(crate) fn activate_publication_with_faults_for_test(
    inputs: PublicationActivationInputs<'_>,
    faults: &dyn PublicationFaultHook,
) -> Result<PublicationJournal> {
    activate_publication_with_fence_and_faults_for_test(inputs, None, faults)
}

/// Fence-bearing twin of [`activate_publication_with_faults_for_test`] used to
/// prove the caller-supplied fence evidence is durable in the journal under the
/// recorded filesystem fault script.
#[cfg(test)]
pub(crate) fn activate_publication_with_fence_and_faults_for_test(
    inputs: PublicationActivationInputs<'_>,
    fence_evidence: Option<PublicationFenceEvidence>,
    faults: &dyn PublicationFaultHook,
) -> Result<PublicationJournal> {
    let io = PublicationIo::with_faults(faults);
    let stage = std::cell::Cell::new(PreStagedActivationStage::Prepare);
    activate_publication_inner(
        inputs,
        ActivationContext {
            io: &io,
            stage: &stage,
            mode: ActivationMode::Replace,
            fence_evidence,
            crawler_admission: None,
        },
    )
}

/// TODO: Document activate_publication_inner.
fn activate_publication_inner(
    inputs: PublicationActivationInputs<'_>,
    context: ActivationContext<'_>,
) -> Result<PublicationJournal> {
    let PublicationActivationInputs {
        paths,
        target,
        transaction_id,
        generation,
        mut manifest,
        inventory,
    } = inputs;
    let io = context.io;
    let target_existed = match context.mode {
        ActivationMode::Replace => paths.target.exists(),
        // Create-only holds the target-scoped publication fence outside the visible
        // tenant namespace and has already proved the target absent. It therefore
        // has no prior tree to digest, back up, or restore.
        ActivationMode::CreateOnly => false,
    };
    let digest_version = journal_digest_version();
    let evidence = prepare_digest_evidence(
        paths,
        &mut manifest,
        inventory,
        target_existed,
        digest_version,
        io,
    );
    let (prior_digest, digest) = match evidence {
        Ok(evidence) => evidence,
        Err(error) => {
            cleanup_unprepared_transaction(paths, &manifest, inventory, &context)?;
            return Err(error);
        }
    };
    if let Err(error) =
        validate_caller_fence_evidence(context.fence_evidence.as_ref()).and_then(|()| {
            verify_staged_committed_seq_watermark(paths, context.fence_evidence.as_ref())
        })
    {
        cleanup_unprepared_transaction(paths, &manifest, inventory, &context)?;
        return Err(error);
    }
    if let Some(admission) = &context.crawler_admission {
        if let Err(error) = admission.validate_before_target_effects() {
            cleanup_unprepared_transaction(paths, &manifest, inventory, &context)?;
            return Err(error);
        }
    }
    let mut journal =
        PublicationJournal::prepare(transaction_id, target, generation, digest, paths.clone());
    journal.prior_digest = prior_digest;
    journal.digest_version = digest_version.journal_value();
    // Attach the caller-supplied fence evidence before the prepared journal is
    // persisted; `apply` preserves it through commit, rollback, and quarantine.
    journal.fence_evidence = context.fence_evidence.clone();
    journal.artifact_manifest = manifest.clone();
    if let Some(admission) = &context.crawler_admission {
        if let Err(error) = journal.bind_crawler_completion(admission.completion.clone()) {
            cleanup_unprepared_transaction(paths, &manifest, inventory, &context)?;
            return Err(error);
        }
    }
    let activation_result = (|| {
        io.checkpoint(PublicationFaultPoint::DuringStagingSync)?;
        sync_tree(&paths.staging, io)?;
        if let Some(admission) = &context.crawler_admission {
            admission.validate_deadline()?;
        }
        persist_journal(paths, &journal, JournalWritePhase::Prepare, io)?;
        io.checkpoint(PublicationFaultPoint::AfterPrepareJournal)?;
        if let Some(admission) = &context.crawler_admission {
            admission.validate_deadline()?;
        }
        promote_staging(paths, &manifest, target_existed, io, context.stage)?;
        io.checkpoint(PublicationFaultPoint::BeforeCommitJournal)?;
        // `apply(Commit)` consumes any pending crawler completion serialized in
        // the prepared journal. Startup repair calls the same transition, so a
        // crash after promotion cannot lose the run success fact.
        let committed = journal.clone().apply(PublicationEvent::Commit)?;
        persist_journal(paths, &committed, JournalWritePhase::Commit, io)?;
        Ok(committed)
    })();
    match activation_result {
        Ok(committed) => {
            let _ = io.checkpoint(PublicationFaultPoint::CommitDurable);
            let _ = io.checkpoint(PublicationFaultPoint::AfterCommitJournal);
            // The success journal is now the atomic run owner. Release the
            // transition exclusion before compacting older crawler journals;
            // each compaction takes the same lock for its complete transition.
            let mode = context.mode;
            drop(context.crawler_admission);
            if mode == ActivationMode::Replace {
                let _ = cleanup_superseded_committed_journals(paths, &committed.target, io);
            }
            let _ = cleanup_publication_residue(paths, io);
            Ok(committed)
        }
        Err(error) => {
            resolve_failed_activation(paths, &manifest, target_existed, journal, io, error)
        }
    }
}

fn cleanup_superseded_committed_journals(
    paths: &PublicationPaths,
    target: &PublicationTarget,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let current_namespace = require_parent(&paths.journal)?;
    let Some(target_root) = current_namespace.parent() else {
        return Ok(());
    };
    cleanup_committed_publication_journals(target_root, target, Some(current_namespace), io)
}

pub(crate) fn retire_committed_publication_journals(
    base: &Path,
    target: &PublicationTarget,
) -> Result<()> {
    let target_root = base.join(super::PUBLICATION_DIR).join(target.as_str());
    reject_symlinked_managed_path_components(base, &target_root, "publication journal cleanup")?;
    if !target_root.exists() {
        return Ok(());
    }
    cleanup_committed_publication_journals(&target_root, target, None, &PublicationIo::production())
}

fn cleanup_committed_publication_journals(
    target_root: &Path,
    target: &PublicationTarget,
    preserved_namespace: Option<&Path>,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for entry in fs::read_dir(target_root)? {
        let entry = entry?;
        let path = entry.path();
        if preserved_namespace == Some(path.as_path()) || !entry.file_type()?.is_dir() {
            continue;
        }
        let journal_path = path.join("journal.json");
        let Ok(raw) = fs::read_to_string(&journal_path) else {
            continue;
        };
        let Ok(journal) = PublicationJournal::from_recovery_json(&raw) else {
            continue;
        };
        // Identity mismatches are repair evidence, not superseded state this
        // activation owns. Delete only a journal bound to this exact namespace.
        if journal.target == *target
            && journal.paths == relative_path_evidence(target, &journal.transaction_id)
            && path.file_name() == Some(std::ffi::OsStr::new(journal.transaction_id.as_str()))
            && journal.phase == PublicationPhase::Committed
            && journal.disposition == Some(PublicationDisposition::Committed)
        {
            if journal.crawler_terminal.is_some() {
                let base = target_root
                    .parent()
                    .and_then(Path::parent)
                    .ok_or_else(|| invalid_publication("publication target root has no base"))?;
                super::CrawlerRunStore::new(base).compact_success(&journal)?;
            }
            io.remove_if_exists(&path)?;
        }
    }
    io.sync_dir(target_root)
}

/// TODO: Document prepare_digest_evidence.
fn prepare_digest_evidence(
    paths: &PublicationPaths,
    manifest: &mut PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    target_existed: bool,
    version: TreeDigestVersion,
    io: &PublicationIo<'_>,
) -> Result<(Option<ContentDigest>, ContentDigest)> {
    validate_manifest_entries(&manifest.entries)?;
    populate_manifest_digests(manifest, io)?;
    io.checkpoint(PublicationFaultPoint::BeforeStagingDigest)?;
    // `target_existed` is the single source of truth for whether a prior tree is
    // there to digest; re-testing `exists()` here would be a second, independently
    // stale answer to the same question.
    let prior_digest = if target_existed {
        io.before_digest(&paths.target)?;
        Some(tenant_tree_digest(&paths.target, inventory, version)?)
    } else {
        None
    };
    io.before_digest(&paths.staging)?;
    let digest = tenant_tree_digest(&paths.staging, inventory, version)?;
    Ok((prior_digest, digest))
}

#[cfg(test)]
thread_local! {
    static JOURNAL_DIGEST_VERSION_FOR_TEST: std::cell::Cell<Option<TreeDigestVersion>> =
        const { std::cell::Cell::new(None) };
}

/// Test-only: journals written on this thread while the guard lives use
/// `version` instead of [`TreeDigestVersion::WRITTEN`].
#[cfg(test)]
pub(super) fn write_journals_with_digest_version_for_test(version: TreeDigestVersion) -> impl Drop {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            JOURNAL_DIGEST_VERSION_FOR_TEST.with(|cell| cell.set(None));
        }
    }
    JOURNAL_DIGEST_VERSION_FOR_TEST.with(|cell| cell.set(Some(version)));
    Restore
}

fn journal_digest_version() -> TreeDigestVersion {
    #[cfg(test)]
    if let Some(version) = JOURNAL_DIGEST_VERSION_FOR_TEST.with(std::cell::Cell::get) {
        return version;
    }
    TreeDigestVersion::WRITTEN
}

fn validate_caller_fence_evidence(evidence: Option<&PublicationFenceEvidence>) -> Result<()> {
    if let Some(evidence) = evidence {
        evidence.validate()?;
    }
    Ok(())
}

/// Prove, before any target mutation, that the staged tree carries a durable
/// `committed_seq` sidecar equal to the drained watermark `W`. This uses the
/// strict, fail-closed reader (never the recovery fail-open one): a missing,
/// non-regular, unreadable, malformed, or mismatched sidecar refuses promotion
/// rather than certifying stale content as `W`. Non-fence activations (move,
/// create-only) carry no watermark and skip the proof.
fn verify_staged_committed_seq_watermark(
    paths: &PublicationPaths,
    evidence: Option<&PublicationFenceEvidence>,
) -> Result<()> {
    let Some(evidence) = evidence else {
        return Ok(());
    };
    let watermark = evidence.watermark().value();
    let staged = read_strict_committed_seq(&paths.staging).map_err(|error| {
        invalid_publication(format!(
            "strict committed_seq watermark proof requires a durable staged sidecar: {error}"
        ))
    })?;
    if staged != watermark {
        return Err(invalid_publication(format!(
            "strict committed_seq watermark proof mismatch: staged committed_seq {staged} does not equal drained watermark {watermark}"
        )));
    }
    Ok(())
}

/// TODO: Document cleanup_unprepared_transaction.
fn cleanup_unprepared_transaction(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    context: &ActivationContext<'_>,
) -> Result<()> {
    let io = context.io;
    let namespace = transaction_namespace(paths)?;
    if paths.journal.exists() {
        cleanup_journaled_retry_drift(paths, manifest, inventory, io)?;
        return Err(invalid_publication(
            "cannot clean up a journaled publication transaction",
        ));
    }
    for entry in &manifest.entries {
        if let Some(promoted) = cleanup_candidate_promoted_path(entry) {
            io.remove_if_exists(&promoted)?;
        }
    }
    io.remove_if_exists(&paths.staging)?;
    io.remove_if_exists(&paths.backup)?;
    io.remove_if_exists(&sidecar_residue_root(paths))?;
    io.remove_if_exists(&paths.journal.with_extension("json.tmp"))?;
    io.remove_if_exists(namespace)?;
    if let Some(target_namespace) = namespace.parent() {
        io.remove_dir_if_empty(target_namespace)?;
    }
    Ok(())
}

fn cleanup_candidate_promoted_path(entry: &PublicationArtifactManifestEntry) -> Option<PathBuf> {
    if entry.root_path.as_os_str().is_empty() {
        return None;
    }
    if validate_relative_path(
        "publication artifact original path",
        &entry.original_relative_path,
    )
    .is_err()
        || validate_relative_path(
            "publication artifact promoted path",
            &entry.promoted_relative_path,
        )
        .is_err()
        || reject_path_escape(&entry.root_path, &entry.original_relative_path).is_err()
        || reject_path_escape(&entry.root_path, &entry.promoted_relative_path).is_err()
    {
        return None;
    }

    let (original, promoted) = resolved_artifact_paths(entry);
    if promoted == original {
        None
    } else {
        Some(promoted)
    }
}

fn cleanup_journaled_retry_drift(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let journal = PublicationJournal::from_recovery_json(&fs::read_to_string(&paths.journal)?)?;
    // A digest version this binary does not know (written by a newer binary)
    // proves nothing either way: keep backup, staging and sidecars, and leave
    // the decision to repair, which quarantines without removing anything.
    let Some(version) = journal.tree_digest_version() else {
        return Ok(());
    };
    let mut remove_staging = journaled_staging_is_retry_drift(paths, &journal, version, inventory);
    if journaled_tree_is_retry_drift(
        &paths.backup,
        journal.prior_digest.as_ref(),
        version,
        inventory,
    ) {
        io.remove_if_exists(&paths.backup)?;
    }
    if cleanup_journaled_sidecar_retry_drift(&journal.artifact_manifest, manifest, io)? {
        remove_staging = true;
    }
    if remove_staging {
        io.remove_if_exists(&paths.staging)?;
    }
    Ok(())
}

fn journaled_staging_is_retry_drift(
    paths: &PublicationPaths,
    journal: &PublicationJournal,
    version: TreeDigestVersion,
    inventory: &TantivyManagedInventory,
) -> bool {
    if !paths.staging.exists() {
        return false;
    }
    journaled_tree_is_retry_drift(&paths.staging, Some(&journal.digest), version, inventory)
}

fn journaled_tree_is_retry_drift(
    path: &Path,
    expected_digest: Option<&ContentDigest>,
    version: TreeDigestVersion,
    inventory: &TantivyManagedInventory,
) -> bool {
    if !path.exists() {
        return false;
    }
    let Some(expected_digest) = expected_digest else {
        return true;
    };
    tenant_tree_digest(path, inventory, version)
        .map(|observed_digest| &observed_digest != expected_digest)
        .unwrap_or(true)
}

fn cleanup_journaled_sidecar_retry_drift(
    journal_manifest: &PublicationArtifactManifest,
    resolved_manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<bool> {
    if !journal_manifest.same_layout_as(resolved_manifest) {
        return Ok(false);
    }
    let mut removed_promoted_evidence = false;
    for (persisted, resolved) in journal_manifest
        .entries
        .iter()
        .zip(&resolved_manifest.entries)
    {
        if persisted.original_relative_path == persisted.promoted_relative_path {
            continue;
        }
        let (_, promoted) = resolved_artifact_paths(resolved);
        if sidecar_artifact_is_retry_drift(&promoted, persisted.promoted_digest.as_ref()) {
            io.remove_if_exists(&promoted)?;
            removed_promoted_evidence |= persisted.promoted_digest.is_some();
        }
    }
    Ok(removed_promoted_evidence)
}

fn sidecar_artifact_is_retry_drift(path: &Path, expected: Option<&ContentDigest>) -> bool {
    if !path.exists() {
        return false;
    }
    let Some(expected) = expected else {
        return true;
    };
    artifact_digest(path)
        .map(|observed| &observed != expected)
        .unwrap_or(true)
}

fn transaction_namespace(paths: &PublicationPaths) -> Result<&Path> {
    paths
        .staging
        .parent()
        .ok_or_else(|| invalid_publication("publication staging path has no transaction namespace"))
}

/// TODO: Document resolve_failed_activation.
fn resolve_failed_activation(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    target_existed: bool,
    journal: PublicationJournal,
    io: &PublicationIo<'_>,
    activation_error: crate::error::FlapjackError,
) -> Result<PublicationJournal> {
    rollback_activation(paths, manifest, target_existed, io)?;
    let rolled_back = journal.clone().apply(PublicationEvent::Rollback)?;
    let rollback_transition = persist_journal(paths, &rolled_back, JournalWritePhase::Rollback, io)
        .and_then(|()| io.checkpoint(PublicationFaultPoint::AfterRollbackJournal));
    if let Err(rollback_error) = rollback_transition {
        if target_existed {
            return Err(rollback_error);
        }
        let quarantined = journal.apply(PublicationEvent::Quarantine)?;
        quarantine_journal(paths, &quarantined, io)?;
    }
    Err(activation_error)
}

/// TODO: Document promote_staging.
fn promote_staging(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    target_existed: bool,
    io: &PublicationIo<'_>,
    activation_stage: &std::cell::Cell<PreStagedActivationStage>,
) -> Result<()> {
    capture_journaled_sidecars(paths, manifest, io)?;
    with_live_name_held(&paths.target, || {
        if target_existed {
            activation_stage.set(PreStagedActivationStage::BackupTarget);
            io.rename(&paths.target, &paths.backup)?;
            io.checkpoint(PublicationFaultPoint::AfterTargetBackup)?;
        }
        activation_stage.set(PreStagedActivationStage::PromoteStaging);
        io.rename(&paths.staging, &paths.target)
    })?;
    promote_journaled_sidecars(manifest, io)?;
    io.checkpoint(PublicationFaultPoint::AfterStagingPromote)?;
    Ok(())
}

/// TODO: Document rollback_activation.
fn rollback_activation(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    target_existed: bool,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let staging_was_promoted = !paths.staging.exists();
    io.remove_if_exists(&paths.staging)?;
    if target_existed && paths.backup.exists() {
        // The promoted tree goes and the backup returns with no reader between.
        with_live_name_held(&paths.target, || {
            io.remove_if_exists(&paths.target)?;
            io.rename(&paths.backup, &paths.target)
        })?;
    } else if !target_existed {
        // A missing staging tree proves this activation completed the atomic
        // staging-to-target rename. If staging is still present, a separately
        // created target won the name and is not ours to remove.
        if staging_was_promoted {
            io.remove_if_exists(&paths.target)?;
        }
        io.remove_if_exists(&paths.backup)?;
    }
    restore_journaled_sidecars(paths, manifest, io)?;
    Ok(())
}

pub(super) fn capture_journaled_sidecars(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for entry in &manifest.entries {
        let original = entry.root_path.join(&entry.original_relative_path);
        let backup = sidecar_backup_path(paths, entry);
        if original.exists() && !backup.exists() {
            copy_path_durably(&original, &backup, io)?;
        }
    }
    Ok(())
}

/// TODO: Document promote_journaled_sidecars.
pub(super) fn promote_journaled_sidecars(
    manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for entry in &manifest.entries {
        if entry.original_relative_path == entry.promoted_relative_path {
            continue;
        }
        let (original, promoted) = resolved_artifact_paths(entry);
        if !promoted.exists() {
            if entry.promoted_digest.is_none() {
                io.remove_if_exists(&original)?;
                continue;
            }
            if artifact_matches_digest(&original, entry.promoted_digest.as_ref(), io)? {
                continue;
            }
            return Err(invalid_publication(format!(
                "promoted publication artifact '{}' does not exist",
                entry.promoted_relative_path.display()
            )));
        }
        io.remove_if_exists(&original)?;
        io.rename(&promoted, &original)?;
    }
    Ok(())
}

fn stage_query_suggestions(
    source: &QsTargetArtifactPaths,
    staged: &QsTargetArtifactPaths,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for (source, staged) in [
        (&source.config_path, &staged.config_path),
        (&source.log_path, &staged.log_path),
        (&source.status_path, &staged.status_path),
    ] {
        stage_artifact_copy(source, staged, io)?;
    }
    Ok(())
}

fn stage_artifact_copy(source: &Path, staged: &Path, io: &PublicationIo<'_>) -> Result<()> {
    io.remove_if_exists(staged)?;
    if source.exists() {
        copy_path_durably(source, staged, io)?;
    }
    Ok(())
}

fn remove_query_suggestions(
    artifacts: &QsTargetArtifactPaths,
    io: &PublicationIo<'_>,
) -> Result<()> {
    io.remove_if_exists(&artifacts.config_path)?;
    io.remove_if_exists(&artifacts.log_path)?;
    io.remove_if_exists(&artifacts.status_path)
}

/// TODO: Document restore_journaled_sidecars.
pub(super) fn restore_journaled_sidecars(
    paths: &PublicationPaths,
    manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for entry in &manifest.entries {
        let (original, promoted) = resolved_artifact_paths(entry);
        let backup = sidecar_backup_path(paths, entry);
        if backup.exists() {
            io.remove_if_exists(&original)?;
            copy_path_durably(&backup, &original, io)?;
        } else if entry.original_digest.is_none() {
            io.remove_if_exists(&original)?;
        }
        if promoted != original {
            io.remove_if_exists(&promoted)?;
        }
    }
    io.remove_if_exists(&sidecar_residue_root(paths))?;
    Ok(())
}

pub(super) fn resolved_artifact_paths(
    entry: &PublicationArtifactManifestEntry,
) -> (PathBuf, PathBuf) {
    (
        entry.root_path.join(&entry.original_relative_path),
        entry.root_path.join(&entry.promoted_relative_path),
    )
}

pub(super) fn sidecar_backup_path(
    paths: &PublicationPaths,
    entry: &PublicationArtifactManifestEntry,
) -> PathBuf {
    paths
        .journal
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sidecars")
        .join(root_key(entry.root))
        .join(&entry.original_relative_path)
}

#[derive(Clone, Copy)]
pub(super) enum JournalWritePhase {
    Prepare,
    Commit,
    Rollback,
}

/// TODO: Document persist_journal.
pub(super) fn persist_journal(
    paths: &PublicationPaths,
    journal: &PublicationJournal,
    phase: JournalWritePhase,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let parent = require_parent(&paths.journal)?;
    io.create_dir_all(parent)?;
    let temp = paths.journal.with_extension("json.tmp");
    io.write_file(&temp, &serde_json::to_vec_pretty(&journal.to_json_value())?)?;
    io.checkpoint(phase.write_checkpoint())?;
    io.sync_file(&temp)?;
    io.rename(&temp, &paths.journal)?;
    io.checkpoint(phase.rename_checkpoint())?;
    io.sync_dir(parent)?;
    Ok(())
}

impl JournalWritePhase {
    fn write_checkpoint(self) -> PublicationFaultPoint {
        match self {
            Self::Prepare => PublicationFaultPoint::DuringPrepareJournalWrite,
            Self::Commit => PublicationFaultPoint::DuringCommitJournalWrite,
            Self::Rollback => PublicationFaultPoint::DuringRollbackJournalWrite,
        }
    }

    fn rename_checkpoint(self) -> PublicationFaultPoint {
        match self {
            Self::Prepare => PublicationFaultPoint::AfterPrepareJournalRename,
            Self::Commit => PublicationFaultPoint::AfterCommitJournalRename,
            Self::Rollback => PublicationFaultPoint::AfterRollbackJournalRename,
        }
    }
}

/// TODO: Document quarantine_journal.
fn quarantine_journal(
    paths: &PublicationPaths,
    journal: &PublicationJournal,
    io: &PublicationIo<'_>,
) -> Result<()> {
    io.create_dir_all(&paths.quarantine)?;
    io.checkpoint(PublicationFaultPoint::DuringQuarantine)?;
    let quarantine_journal = paths.quarantine.join("journal.json");
    io.write_file(
        &quarantine_journal,
        &serde_json::to_vec_pretty(&journal.to_json_value())?,
    )?;
    io.sync_file(&quarantine_journal)?;
    io.sync_dir(&paths.quarantine)?;
    Ok(())
}

/// TODO: Document validate_manifest_entries.
pub(super) fn validate_manifest_entries(
    entries: &[PublicationArtifactManifestEntry],
) -> Result<()> {
    let mut owners = BTreeSet::new();
    for entry in entries {
        validate_manifest_entry(entry)?;
        reject_overlapping_manifest_entry(&owners, entry.root, &entry.original_relative_path)?;
        let original_key = (entry.root, entry.original_relative_path.clone());
        if !owners.insert(original_key) {
            return Err(invalid_publication(format!(
                "duplicate publication artifact ownership '{}'",
                entry.original_relative_path.display()
            )));
        }
        if entry.promoted_relative_path != entry.original_relative_path {
            reject_overlapping_manifest_entry(&owners, entry.root, &entry.promoted_relative_path)?;
            let promoted_key = (entry.root, entry.promoted_relative_path.clone());
            if !owners.insert(promoted_key) {
                return Err(invalid_publication(format!(
                    "duplicate publication artifact ownership '{}'",
                    entry.promoted_relative_path.display()
                )));
            }
        }
    }
    Ok(())
}

/// TODO: Document reject_overlapping_manifest_entry.
fn reject_overlapping_manifest_entry(
    owners: &BTreeSet<(PublicationArtifactRoot, PathBuf)>,
    root: PublicationArtifactRoot,
    relative_path: &Path,
) -> Result<()> {
    if owners.iter().any(|(owned_root, owned_path)| {
        *owned_root == root
            && (owned_path.starts_with(relative_path) || relative_path.starts_with(owned_path))
    }) {
        return Err(invalid_publication(format!(
            "overlapping publication artifact ownership '{}'",
            relative_path.display()
        )));
    }
    Ok(())
}

/// TODO: Document validate_manifest_entry.
fn validate_manifest_entry(entry: &PublicationArtifactManifestEntry) -> Result<()> {
    validate_relative_path(
        "publication artifact original path",
        &entry.original_relative_path,
    )?;
    validate_relative_path(
        "publication artifact promoted path",
        &entry.promoted_relative_path,
    )?;
    if !entry.root_path.as_os_str().is_empty() {
        reject_path_escape(&entry.root_path, &entry.original_relative_path)?;
        reject_path_escape(&entry.root_path, &entry.promoted_relative_path)?;
        reject_symlinked_manifest_path(&entry.root_path, &entry.original_relative_path)?;
        reject_symlinked_manifest_path(&entry.root_path, &entry.promoted_relative_path)?;
    }
    let policy = artifact_policy_table()
        .iter()
        .find(|policy| policy.key == entry.policy_key)
        .ok_or_else(|| invalid_publication("unknown publication artifact policy"))?;
    if policy.disposition != ArtifactDisposition::Journal {
        return Err(invalid_publication(
            "manifest entry must use a journaled artifact policy",
        ));
    }
    let root = match entry.root {
        PublicationArtifactRoot::QuerySuggestions => ExternalArtifactRoot::QuerySuggestions,
        PublicationArtifactRoot::Analytics => ExternalArtifactRoot::Analytics,
    };
    let known = vec![
        entry.original_relative_path.clone(),
        entry.promoted_relative_path.clone(),
    ];
    classify_external_relative_path(root, &entry.original_relative_path, &known)?;
    classify_external_relative_path(root, &entry.promoted_relative_path, &known)?;
    Ok(())
}

fn populate_manifest_digests(
    manifest: &mut PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for entry in &mut manifest.entries {
        entry.original_digest =
            digest_existing_artifact(&entry.root_path.join(&entry.original_relative_path), io)?;
        entry.promoted_digest =
            digest_existing_artifact(&entry.root_path.join(&entry.promoted_relative_path), io)?;
    }
    Ok(())
}

fn digest_existing_artifact(path: &Path, io: &PublicationIo<'_>) -> Result<Option<ContentDigest>> {
    if !path.exists() {
        return Ok(None);
    }
    io.before_digest(path)?;
    artifact_digest(path).map(Some)
}

pub(super) fn artifact_digest(path: &Path) -> Result<ContentDigest> {
    let mut records = Vec::new();
    collect_artifact_digest_records(path, path, &mut records)?;
    records.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let mut hasher = Sha256::new();
    for record in records {
        hasher.update((record.relative_path.len() as u64).to_be_bytes());
        hasher.update(record.relative_path.as_bytes());
        hasher.update([record.entry_type]);
        hasher.update((record.bytes.len() as u64).to_be_bytes());
        hasher.update(&record.bytes);
    }
    ContentDigest::new(format!("sha256:{:x}", hasher.finalize()))
}

fn artifact_matches_digest(
    path: &Path,
    expected: Option<&ContentDigest>,
    io: &PublicationIo<'_>,
) -> Result<bool> {
    if !path.exists() || expected.is_none() {
        return Ok(false);
    }
    io.before_digest(path)?;
    Ok(Some(&artifact_digest(path)?) == expected)
}

struct ArtifactDigestRecord {
    relative_path: String,
    entry_type: u8,
    bytes: Vec<u8>,
}

/// TODO: Document collect_artifact_digest_records.
fn collect_artifact_digest_records(
    root: &Path,
    current: &Path,
    records: &mut Vec<ArtifactDigestRecord>,
) -> Result<()> {
    let metadata = fs::symlink_metadata(current)?;
    if metadata.file_type().is_symlink() {
        return Err(invalid_publication(format!(
            "refusing symlink publication artifact '{}'",
            current.display()
        )));
    }
    let relative = current.strip_prefix(root).unwrap_or(current);
    let key = if relative.as_os_str().is_empty() {
        ".".to_string()
    } else {
        relative
            .to_str()
            .map(|value| value.replace('\\', "/"))
            .ok_or_else(|| invalid_publication("publication artifact path is not UTF-8"))?
    };
    if metadata.is_dir() {
        records.push(ArtifactDigestRecord {
            relative_path: key,
            entry_type: b'd',
            bytes: Vec::new(),
        });
        for entry in fs::read_dir(current)? {
            collect_artifact_digest_records(root, &entry?.path(), records)?;
        }
    } else if metadata.is_file() {
        records.push(ArtifactDigestRecord {
            relative_path: key,
            entry_type: b'f',
            bytes: fs::read(current)?,
        });
    } else {
        return Err(invalid_publication(format!(
            "unsupported publication artifact '{}'",
            current.display()
        )));
    }
    Ok(())
}

fn reject_path_escape(root: &Path, relative: &Path) -> Result<()> {
    let joined = root.join(relative);
    if !joined.starts_with(root) {
        return Err(invalid_publication(format!(
            "publication artifact path '{}' escapes root '{}'",
            relative.display(),
            root.display()
        )));
    }
    Ok(())
}

fn reject_symlinked_manifest_path(root: &Path, relative: &Path) -> Result<()> {
    super::fsops::reject_symlinked_managed_path_components(
        root,
        &root.join(relative),
        "publication artifact",
    )?;
    Ok(())
}

fn sync_tree(path: &Path, io: &PublicationIo<'_>) -> Result<()> {
    let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let child = entry.path();
        if crate::index::utils::is_temporary_entry(&child) {
            continue;
        }
        let metadata = fs::symlink_metadata(&child)?;
        if metadata.is_dir() {
            sync_tree(&child, io)?;
        } else if metadata.is_file() {
            io.sync_file(&child)?;
        }
    }
    io.sync_dir(path)?;
    Ok(())
}

/// TODO: Document copy_path_durably.
pub(super) fn copy_path_durably(from: &Path, to: &Path, io: &PublicationIo<'_>) -> Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    if metadata.file_type().is_symlink() {
        return Err(invalid_publication(format!(
            "refusing symlink publication artifact '{}'",
            from.display()
        )));
    }
    if metadata.is_dir() {
        copy_dir_durably(from, to, io)
    } else if metadata.is_file() {
        copy_file_durably(from, to, io)
    } else {
        Err(invalid_publication(format!(
            "unsupported publication artifact '{}'",
            from.display()
        )))
    }
}

fn copy_dir_durably(from: &Path, to: &Path, io: &PublicationIo<'_>) -> Result<()> {
    io.create_dir_all(to)?;
    io.sync_dir(to)?;
    let mut entries = fs::read_dir(from)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        copy_path_durably(&entry.path(), &to.join(entry.file_name()), io)?;
    }
    io.sync_dir(to)?;
    io.sync_dir(require_parent(to)?)?;
    Ok(())
}

fn copy_file_durably(from: &Path, to: &Path, io: &PublicationIo<'_>) -> Result<()> {
    let parent = require_parent(to)?;
    io.create_dir_all(parent)?;
    io.copy_file(from, to)?;
    io.sync_file(to)?;
    io.sync_dir(parent)?;
    Ok(())
}

pub(super) fn rename_path(from: &Path, to: &Path, io: &PublicationIo<'_>) -> Result<()> {
    io.rename(from, to)
}

pub(super) fn remove_path_if_exists(path: &Path, io: &PublicationIo<'_>) -> Result<()> {
    io.remove_if_exists(path)
}

pub(super) fn cleanup_publication_residue(
    paths: &PublicationPaths,
    io: &PublicationIo<'_>,
) -> Result<()> {
    io.checkpoint(PublicationFaultPoint::DuringCleanup)?;
    io.remove_if_exists(&paths.staging)?;
    io.remove_if_exists(&sidecar_residue_root(paths))?;
    io.remove_if_exists(&paths.backup)?;
    Ok(())
}

fn require_parent(path: &Path) -> Result<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid_publication(format!("path '{}' has no parent", path.display())))
}

fn root_key(root: PublicationArtifactRoot) -> &'static str {
    match root {
        PublicationArtifactRoot::QuerySuggestions => "query_suggestions",
        PublicationArtifactRoot::Analytics => "analytics",
    }
}

pub(super) fn sidecar_residue_root(paths: &PublicationPaths) -> PathBuf {
    paths
        .journal
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sidecars")
}

/// TODO: Document query_suggestions_manifest_entries.
fn query_suggestions_manifest_entries(
    original: QsTargetArtifactPaths,
    promoted: QsTargetArtifactPaths,
) -> Result<Vec<PublicationArtifactManifestEntry>> {
    let pairs = [
        (original.config_path, promoted.config_path),
        (original.log_path, promoted.log_path),
        (original.status_path, promoted.status_path),
    ];
    pairs
        .into_iter()
        .map(|(original_path, promoted_path)| {
            journaled_resolved_entry(
                "query_suggestions",
                PublicationArtifactRoot::QuerySuggestions,
                &original.root_dir,
                original_path,
                promoted_path,
            )
        })
        .collect()
}

fn analytics_manifest_entry(
    original: AnalyticsTargetArtifactPaths,
    promoted: AnalyticsTargetArtifactPaths,
) -> Result<PublicationArtifactManifestEntry> {
    journaled_resolved_entry(
        "analytics",
        PublicationArtifactRoot::Analytics,
        &original.data_dir,
        original.index_root,
        promoted.index_root,
    )
}

fn journaled_resolved_entry(
    policy_key: &'static str,
    root: PublicationArtifactRoot,
    root_path: &Path,
    original_path: PathBuf,
    promoted_path: PathBuf,
) -> Result<PublicationArtifactManifestEntry> {
    Ok(PublicationArtifactManifestEntry::journaled(
        policy_key,
        root,
        strip_resolved_root(root_path, &original_path)?,
        strip_resolved_root(root_path, &promoted_path)?,
        root_path.to_path_buf(),
    ))
}

fn strip_resolved_root(root_path: &Path, path: &Path) -> Result<PathBuf> {
    let relative = path.strip_prefix(root_path).map_err(|_| {
        invalid_publication(format!(
            "resolved publication artifact '{}' escapes root '{}'",
            path.display(),
            root_path.display()
        ))
    })?;
    validate_relative_path("resolved publication artifact path", relative)?;
    Ok(relative.to_path_buf())
}

#[cfg(test)]
mod sync_tree_tests {
    use super::*;
    use crate::index::manager::publication::fault::{PublicationFaultScript, PublicationOperation};
    use tempfile::TempDir;

    #[test]
    fn sync_tree_ignores_atomic_write_temporary_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("tenant");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index_meta.json"), b"published").unwrap();
        fs::write(
            root.join(".tmp.index_meta.json.123.456.0.tmp"),
            b"in flight",
        )
        .unwrap();
        fs::write(root.join(".index_meta.json.tmp"), b"legacy metadata temp").unwrap();
        fs::write(
            root.join(".committed_seq.42.99.tmp"),
            b"legacy watermark temp",
        )
        .unwrap();
        let operations = PublicationFaultScript::recording();

        sync_tree(&root, &PublicationIo::with_faults(&operations)).unwrap();

        let synced_files = operations
            .operations()
            .into_iter()
            .filter_map(|operation| match operation {
                PublicationOperation::SyncFile(path) => Some(path),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            synced_files,
            vec![root.join("index_meta.json")],
            "publication sync must exclude current and legacy atomic-write temporary files"
        );
    }
}
