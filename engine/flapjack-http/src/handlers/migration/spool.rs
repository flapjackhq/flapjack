//! Stub summary for engine/flapjack-http/src/handlers/migration/spool.rs.
// Stage 2 builds this migration-local persistence owner before later stages wire callers.
use chrono::{DateTime, Duration, Utc};
use flapjack::index::manager::publication::{
    PublicationGenerationEvidence, PublicationPaths, PublicationStagingBaselineProof,
    PublicationTarget, PublicationTransactionId,
};
use fs2::{available_space, FileExt};
use serde::{de, Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
#[cfg(test)]
use std::io::Seek;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub(super) const SPOOL_ROOT: &str = "migration_exports";
const JOBS_DIR: &str = "jobs";
const MANIFEST_FILE: &str = "manifest.json";
const SPOOL_FORMAT_VERSION: u32 = 1;
const MIGRATION_PHASE_FILE: &str = "migration_phase.json";
pub(super) const PENDING_IMPORT_BATCH_FILE: &str = "pending_import_batch.json";
const ASYNC_MIGRATION_METADATA_FILE: &str = "async_migration.json";
const PRIVACY_SCRUB_INTENT_FILE: &str = "privacy_scrub_intent.json";
const ROOT_LOCK_FILE: &str = ".root.lock";
const JOB_LOCK_FILE: &str = ".job.lock";
#[cfg(test)]
const FAIL_NEXT_MIGRATION_PHASE_COMMIT_FILE: &str = ".fail-next-migration-phase-commit";
// Keep the Stage 2 filename so in-progress jobs remain resumable across upgrades.
const COMPLETED_DOCUMENTS_FILE: &str = "completed_object_ids";
const COMPLETED_RULES_FILE: &str = "completed_rule_ids";
const COMPLETED_SYNONYMS_FILE: &str = "completed_synonym_ids";
const TEMP_PREFIX: &str = ".fj-spool-tmp-";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SpoolLimits {
    pub max_compressed_page_bytes: u64,
    pub max_decompressed_page_bytes: u64,
    pub max_items_per_resource: u64,
    pub max_bytes_per_job: u64,
    pub max_global_bytes: u64,
    pub minimum_free_bytes: u64,
    pub max_staged_artifacts: u64,
    pub max_staged_artifact_bytes: u64,
    pub retention_seconds: i64,
}

impl Default for SpoolLimits {
    fn default() -> Self {
        Self {
            max_compressed_page_bytes: 8 * 1024 * 1024,
            max_decompressed_page_bytes: 64 * 1024 * 1024,
            // Exact Algolia free Build-plan parity; higher caps wait for ROADMAP sidecar scaling.
            max_items_per_resource: 1_000_000,
            max_bytes_per_job: 4 * 1024 * 1024 * 1024,
            max_global_bytes: 16 * 1024 * 1024 * 1024,
            minimum_free_bytes: 512 * 1024 * 1024,
            max_staged_artifacts: 8,
            max_staged_artifact_bytes: 128 * 1024 * 1024,
            retention_seconds: 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ResourceDenominators {
    pub settings: u64,
    pub documents: u64,
    pub rules: u64,
    pub synonyms: u64,
    pub config: u64,
}

impl ResourceDenominators {
    /// Derived-source configuration is captured alongside an export but is not
    /// part of the source's own resource completion, so `config` stays out of
    /// the progress denominator the public status reports.
    fn total(self) -> u64 {
        self.settings + self.documents + self.rules + self.synonyms
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
struct ResourceCounters {
    settings: u64,
    documents: u64,
    rules: u64,
    synonyms: u64,
    config: u64,
}

impl ResourceCounters {
    /// Mirrors [`ResourceDenominators::total`]: derived-source configuration is
    /// excluded so committing it can never push reported progress past its
    /// denominator.
    fn total(self) -> u64 {
        self.settings + self.documents + self.rules + self.synonyms
    }

    fn from_visible_artifacts<'a>(artifacts: impl Iterator<Item = &'a ArtifactManifest>) -> Self {
        let mut counters = Self::default();
        for artifact in artifacts {
            counters.add(artifact.kind, artifact.item_count);
        }
        counters
    }

    fn add(&mut self, kind: ArtifactKind, count: u64) {
        match kind {
            ArtifactKind::Settings => self.settings += count,
            ArtifactKind::DocumentPage => self.documents += count,
            ArtifactKind::RulesPage => self.rules += count,
            ArtifactKind::SynonymsPage => self.synonyms += count,
            ArtifactKind::Config => self.config += count,
        }
    }
}

/// Field names of the derived-configuration record persisted under
/// [`ArtifactKind::Config`]. Shared by the writer and the accepted reader so the
/// record shape has exactly one owner.
const DERIVED_SOURCE_NAME_FIELD: &str = "sourceName";
const DERIVED_SOURCE_SETTINGS_FIELD: &str = "settings";
/// The derived-settings record is always a single `{sourceName, settings}`
/// object, so its manifest `item_count` is exactly this. The writer stamps it
/// and the accepted reader fails closed on any drift from it.
const DERIVED_SOURCE_SETTINGS_ITEM_COUNT: u64 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum ArtifactKind {
    Settings,
    DocumentPage,
    RulesPage,
    SynonymsPage,
    Config,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
enum ObjectResource {
    Documents,
    Rules,
    Synonyms,
}

impl ObjectResource {
    fn artifact_kind(self) -> ArtifactKind {
        match self {
            Self::Documents => ArtifactKind::DocumentPage,
            Self::Rules => ArtifactKind::RulesPage,
            Self::Synonyms => ArtifactKind::SynonymsPage,
        }
    }
}

impl ArtifactKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::DocumentPage => "documents",
            Self::RulesPage => "rules",
            Self::SynonymsPage => "synonyms",
            Self::Config => "config",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum LifecycleState {
    Running,
    Interrupted,
    Accepted,
    Failed,
    Deleting,
    Deleted,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum MigrationPhase {
    Submitted,
    Exporting,
    Preparing,
    Staging,
    Activating,
}

impl MigrationPhase {
    /// Position of the phase in the fixed forward workflow. Later async runners
    /// reuse this ordering rather than defining a second state machine.
    fn order(self) -> u8 {
        match self {
            Self::Submitted => 0,
            Self::Exporting => 1,
            Self::Preparing => 2,
            Self::Staging => 3,
            Self::Activating => 4,
        }
    }

    /// A phase may only stay put (idempotent re-issue) or advance to the very
    /// next phase. Skipping ahead or regressing is never a legal durable edge.
    fn can_advance_to(self, next: Self) -> bool {
        next.order() == self.order() || next.order() == self.order() + 1
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum MigrationDisposition {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MigrationExportProgress {
    pub completed: u64,
    pub total: u64,
}

/// Durable snapshot of a successful import's activation facts. These counts and
/// warnings are computed once by `activated_response` in the import pipeline and
/// only carried here for persistence; the spool never recomputes them, which is
/// why this type is independent of the HTTP response types in `mod.rs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MigrationImportOutcome {
    pub settings_applied: bool,
    #[serde(default)]
    pub objects_imported: usize,
    pub synonyms_imported: usize,
    pub rules_imported: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<MigrationImportWarning>,
}

/// One import translation or sidecar warning, mirrored field-for-field from the
/// import pipeline's `MigrateWarning` so it can round-trip through job state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MigrationImportWarning {
    pub code: String,
    pub message: String,
    pub resource: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<usize>,
    pub json_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MigrationPhaseRecord {
    pub job_uuid: Uuid,
    pub phase: MigrationPhase,
    pub disposition: MigrationDisposition,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_progress: Option<MigrationExportProgress>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<DateTime<Utc>>,
    // Only a successful import activation carries an outcome. Running, failed,
    // cancelled, and non-import (privacy-scrub) jobs leave this `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_outcome: Option<MigrationImportOutcome>,
    // Typed translation locators or numeric import-write state; never raw
    // source/parser/log messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_diagnostics: Vec<MigrationImportWarning>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AsyncMigrationOperationKind {
    #[default]
    SourceImport,
    BulkReplace,
}

impl AsyncMigrationOperationKind {
    fn is_source_import(&self) -> bool {
        *self == Self::SourceImport
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct AsyncMigrationMetadata {
    pub job_uuid: Uuid,
    #[serde(
        default,
        skip_serializing_if = "super::AsyncMigrationSourceProvider::is_algolia"
    )]
    pub source_provider: super::AsyncMigrationSourceProvider,
    #[serde(skip_serializing_if = "AsyncMigrationOperationKind::is_source_import")]
    pub operation_kind: AsyncMigrationOperationKind,
    pub target_index: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<super::MigrationTopology>,
    #[serde(
        default,
        skip_serializing_if = "AsyncMigrationPublicationSemantic::is_create_only"
    )]
    pub publication_semantic: AsyncMigrationPublicationSemantic,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_baseline: Option<PublicationStagingBaselineProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticated_app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_transaction_id: Option<PublicationTransactionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_publication_generation: Option<PublicationGenerationEvidence>,
}

impl<'de> Deserialize<'de> for AsyncMigrationMetadata {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct MetadataWire {
            job_uuid: Uuid,
            #[serde(default)]
            source_provider: Option<String>,
            #[serde(default)]
            operation_kind: AsyncMigrationOperationKind,
            target_index: String,
            #[serde(default)]
            topology: Option<super::MigrationTopology>,
            #[serde(default)]
            publication_semantic: AsyncMigrationPublicationSemantic,
            #[serde(default)]
            replacement_baseline: Option<PublicationStagingBaselineProof>,
            #[serde(default)]
            authenticated_app_id: Option<String>,
            #[serde(default)]
            publication_transaction_id: Option<PublicationTransactionId>,
            #[serde(default)]
            expected_publication_generation: Option<PublicationGenerationEvidence>,
        }

        let wire = MetadataWire::deserialize(deserializer)?;
        let (source_provider, operation_kind) =
            decode_async_metadata_provider(wire.source_provider.as_deref(), wire.operation_kind)
                .map_err(de::Error::custom)?;
        Ok(Self {
            job_uuid: wire.job_uuid,
            source_provider,
            operation_kind,
            target_index: wire.target_index,
            topology: wire.topology,
            publication_semantic: wire.publication_semantic,
            replacement_baseline: wire.replacement_baseline,
            authenticated_app_id: wire.authenticated_app_id,
            publication_transaction_id: wire.publication_transaction_id,
            expected_publication_generation: wire.expected_publication_generation,
        })
    }
}

fn decode_async_metadata_provider(
    source_provider: Option<&str>,
    operation_kind: AsyncMigrationOperationKind,
) -> Result<
    (
        super::AsyncMigrationSourceProvider,
        AsyncMigrationOperationKind,
    ),
    String,
> {
    match source_provider {
        None => Ok((super::AsyncMigrationSourceProvider::Algolia, operation_kind)),
        Some("bulk_replace") => Ok((
            super::AsyncMigrationSourceProvider::Algolia,
            AsyncMigrationOperationKind::BulkReplace,
        )),
        Some(provider) => super::AsyncMigrationSourceProvider::parse(provider)
            .map(|parsed| (parsed, operation_kind))
            .ok_or_else(|| format!("unknown source_provider '{provider}'")),
    }
}

struct AsyncMigrationMetadataFields<'a> {
    job_uuid: Uuid,
    target_index: &'a str,
    authenticated_app_id: Option<&'a str>,
    publication_semantic: AsyncMigrationPublicationSemantic,
    replacement_baseline: Option<PublicationStagingBaselineProof>,
    source_provider: super::AsyncMigrationSourceProvider,
    operation_kind: AsyncMigrationOperationKind,
    topology: Option<super::MigrationTopology>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AsyncMigrationPublicationSemantic {
    #[default]
    CreateOnly,
    ReplaceExisting,
}

impl AsyncMigrationPublicationSemantic {
    fn is_create_only(&self) -> bool {
        *self == Self::CreateOnly
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PrivacyScrubIntent {
    pub kind: String,
    #[serde(rename = "scrubId")]
    pub scrub_id: String,
    pub tenant: String,
    #[serde(rename = "expectedGeneration")]
    pub expected_generation: String,
    #[serde(rename = "objectIDs")]
    pub object_ids: Vec<String>,
    #[serde(rename = "synonymIDs")]
    pub synonym_ids: Vec<String>,
    #[serde(rename = "ruleIDs")]
    pub rule_ids: Vec<String>,
    #[serde(rename = "authenticatedAppId")]
    pub authenticated_app_id: String,
    #[serde(rename = "createdAt")]
    pub created_at: DateTime<Utc>,
}

pub(crate) struct PrivacyScrubIntentFields {
    pub scrub_id: String,
    pub tenant: String,
    pub expected_generation: String,
    pub object_ids: Vec<String>,
    pub synonym_ids: Vec<String>,
    pub rule_ids: Vec<String>,
    pub authenticated_app_id: String,
    pub created_at: DateTime<Utc>,
}

impl PrivacyScrubIntent {
    pub(crate) fn from_fields(fields: PrivacyScrubIntentFields) -> Self {
        Self {
            kind: "privacy_scrub_intent".to_string(),
            scrub_id: fields.scrub_id,
            tenant: fields.tenant,
            expected_generation: fields.expected_generation,
            object_ids: fields.object_ids,
            synonym_ids: fields.synonym_ids,
            rule_ids: fields.rule_ids,
            authenticated_app_id: fields.authenticated_app_id,
            created_at: fields.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrivacyScrubAdmission {
    Created {
        job_uuid: Uuid,
        phase: MigrationPhaseRecord,
        intent: PrivacyScrubIntent,
    },
    Duplicate {
        job_uuid: Uuid,
        phase: MigrationPhaseRecord,
        intent: PrivacyScrubIntent,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MigrationCancelRequest {
    Requested(MigrationPhaseRecord),
    TooLate(MigrationPhaseRecord),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum ArtifactState {
    Staged,
    Visible,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArtifactManifest {
    kind: ArtifactKind,
    state: ArtifactState,
    temp_path: String,
    final_path: String,
    compressed_bytes: u64,
    decompressed_bytes: u64,
    item_count: u64,
    digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
struct SidecarManifest {
    generation: u64,
    length: u64,
    digest: String,
    count: u64,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct CompletedResourceKey {
    job_uuid: Uuid,
    resource: ObjectResource,
}

#[derive(Debug)]
struct CachedCompletedIds {
    generation: u64,
    length: u64,
    digest: String,
    count: u64,
    digest_state: u64,
    ids: HashSet<String>,
}

impl CachedCompletedIds {
    fn matches(&self, sidecar: &SidecarManifest) -> bool {
        self.generation == sidecar.generation
            && self.length == sidecar.length
            && self.digest == sidecar.digest
            && self.count == sidecar.count
    }
}

#[derive(Debug, Default)]
struct CompletedIdCache {
    entries: HashMap<CompletedResourceKey, CachedCompletedIds>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub(crate) struct ResourceCompletion {
    pub complete: bool,
    pub count: u64,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub(crate) struct ResourceCompletions {
    pub settings: ResourceCompletion,
    pub documents: ResourceCompletion,
    pub rules: ResourceCompletion,
    pub synonyms: ResourceCompletion,
}

impl ResourceCompletions {
    fn all_complete(&self) -> bool {
        self.settings.complete
            && self.documents.complete
            && self.rules.complete
            && self.synonyms.complete
    }
}

/// TODO: Document SpoolManifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SpoolManifest {
    job_uuid: Uuid,
    #[serde(default)]
    spool_format_version: u32,
    public_handle: String,
    checkpoint_handle: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    lifecycle: LifecycleState,
    source_identity_digest: String,
    limits: SpoolLimits,
    counters: ResourceCounters,
    denominators: ResourceDenominators,
    bytes_committed: u64,
    artifacts: Vec<ArtifactManifest>,
    completed_objects: SidecarManifest,
    #[serde(default)]
    completed_rules: SidecarManifest,
    #[serde(default)]
    completed_synonyms: SidecarManifest,
    #[serde(default)]
    resource_completions: ResourceCompletions,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PublicExportView {
    pub job_uuid: Uuid,
    pub public_handle: String,
    pub checkpoint_handle: String,
    pub state: String,
    pub progress: SpoolProgress,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SpoolProgress {
    pub completed: u64,
    pub total: u64,
    pub ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExportCheckpoint {
    pub job_uuid: Uuid,
    pub source_identity_digest: String,
    pub state: String,
    pub progress: SpoolProgress,
    pub resources: ResourceCompletions,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedArtifactForTest {
    pub temp_path: String,
    pub final_path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct AcceptedSpoolReader {
    store: SpoolStore,
    job_uuid: Uuid,
    settings: ArtifactManifest,
    documents: Vec<ArtifactManifest>,
    rules: Vec<ArtifactManifest>,
    synonyms: Vec<ArtifactManifest>,
    derived_configuration: Vec<ArtifactManifest>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AcceptedSpoolPage {
    pub(crate) page_index: usize,
    pub(crate) manifest_count: u64,
    pub(crate) stable_ids: Vec<String>,
    pub(crate) items: Vec<serde_json::Value>,
}

pub(crate) struct AcceptedSpoolPageIter<'a> {
    store: &'a SpoolStore,
    job_uuid: Uuid,
    resource: ObjectResource,
    artifacts: &'a [ArtifactManifest],
    position: usize,
    stable_id_offset: usize,
    stable_ids: Option<Vec<String>>,
    finished: bool,
}

/// TODO: Document SpoolErrorKind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpoolErrorKind {
    Io,
    ManifestCorrupt,
    JobNotFound,
    #[cfg(test)]
    PublicHandleNotFound,
    JobDeleting,
    CompressedPageBytesExceeded,
    DecompressedPageBytesExceeded,
    ResourceItemCountExceeded,
    JobBytesExceeded,
    GlobalBytesExceeded,
    FreeSpaceFloor,
    StagedArtifactCountExceeded,
    StagedArtifactBytesExceeded,
    InvalidRelativePath,
    InvalidSourceIdentityDigest,
    #[cfg(test)]
    InvalidCompletedResourceId,
    CheckpointHandleNotFound,
    SourceIdentityMismatch,
    ResourceVerificationFailed,
    ResourceComplete,
    ResourcesIncomplete,
    JobTerminal,
    JobNotAccepted,
    JobNotInterrupted,
    UnsupportedArtifactKind,
    UnsupportedSpoolFormat,
    InvalidPhaseTransition,
    PrivacyScrubIntentCollision,
}

#[derive(Debug)]
pub(crate) struct SpoolError {
    kind: SpoolErrorKind,
    source: Option<io::Error>,
}

impl SpoolError {
    pub(crate) fn new(kind: SpoolErrorKind) -> Self {
        Self { kind, source: None }
    }

    fn io(error: io::Error) -> Self {
        Self {
            kind: SpoolErrorKind::Io,
            source: Some(error),
        }
    }

    pub(crate) fn kind(&self) -> SpoolErrorKind {
        self.kind
    }
}

impl fmt::Display for SpoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "migration spool error: {:?}", self.kind)
    }
}

impl std::error::Error for SpoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}

impl From<io::Error> for SpoolError {
    fn from(error: io::Error) -> Self {
        SpoolError::io(error)
    }
}

type SpoolResult<T> = Result<T, SpoolError>;

fn create_spool_layout(root: &Path) -> SpoolResult<()> {
    fs::create_dir_all(root.join(JOBS_DIR))?;
    Ok(())
}

fn warn_spool_garbage_collection_error(job_uuid: Uuid, error: &SpoolError) {
    tracing::warn!(
        job_uuid = %job_uuid,
        error_kind = ?error.kind(),
        "migration spool garbage collection skipped job"
    );
}

struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SpoolStore {
    root: PathBuf,
    limits: SpoolLimits,
    fixed_now: Option<DateTime<Utc>>,
    free_bytes: Option<u64>,
    completed_ids: Arc<Mutex<CompletedIdCache>>,
}

fn privacy_scrub_identity_matches(
    existing: &PrivacyScrubIntent,
    requested: &PrivacyScrubIntent,
) -> bool {
    existing.scrub_id == requested.scrub_id
        && privacy_scrub_core_identity_matches(existing, requested)
}

fn privacy_scrub_identity_without_id_matches(
    existing: &PrivacyScrubIntent,
    requested: &PrivacyScrubIntent,
) -> bool {
    existing.scrub_id != requested.scrub_id
        && privacy_scrub_core_identity_matches(existing, requested)
}

fn privacy_scrub_core_identity_matches(
    existing: &PrivacyScrubIntent,
    requested: &PrivacyScrubIntent,
) -> bool {
    existing.authenticated_app_id == requested.authenticated_app_id
        && existing.tenant == requested.tenant
        && existing.expected_generation == requested.expected_generation
        && existing.object_ids == requested.object_ids
        && existing.synonym_ids == requested.synonym_ids
        && existing.rule_ids == requested.rule_ids
}

impl SpoolStore {
    pub(crate) fn new(data_root: &Path, limits: SpoolLimits) -> SpoolResult<Self> {
        Self::open(data_root, limits, None, None)
    }

    pub(crate) fn probe_initial_creation(data_root: &Path) -> SpoolResult<()> {
        let probe_root = data_root.join(format!(".{SPOOL_ROOT}_probe_{}", Uuid::new_v4()));
        if let Err(error) = create_spool_layout(&probe_root) {
            let _ = fs::remove_dir(&probe_root);
            return Err(error);
        }

        let probe_jobs = probe_root.join(JOBS_DIR);
        fs::remove_dir(&probe_jobs)?;
        fs::remove_dir(&probe_root)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(
        data_root: &Path,
        limits: SpoolLimits,
        now: DateTime<Utc>,
        free_bytes: u64,
    ) -> SpoolResult<Self> {
        Self::open(data_root, limits, Some(now), Some(free_bytes))
    }

    /// TODO: Document SpoolStore.open.
    fn open(
        data_root: &Path,
        limits: SpoolLimits,
        fixed_now: Option<DateTime<Utc>>,
        free_bytes: Option<u64>,
    ) -> SpoolResult<Self> {
        let root = data_root.join(SPOOL_ROOT);
        create_spool_layout(&root)?;
        Ok(Self {
            root,
            limits,
            fixed_now,
            free_bytes,
            completed_ids: Arc::new(Mutex::new(CompletedIdCache::default())),
        })
    }

    fn now(&self) -> DateTime<Utc> {
        self.fixed_now.unwrap_or_else(Utc::now)
    }

    /// TODO: Document SpoolStore.create_migration_phase.
    pub(crate) fn create_migration_phase(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let job_dir = self.job_dir(job_uuid);
        if job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        create_private_dir(&job_dir)?;
        let record = self.initial_migration_phase_record(job_uuid);
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    /// TODO: Document SpoolStore.create_async_migration_admission.
    #[cfg(test)]
    pub(crate) fn create_async_migration_admission(
        &self,
        job_uuid: Uuid,
        target_index: &str,
        publication_semantic: AsyncMigrationPublicationSemantic,
    ) -> SpoolResult<MigrationPhaseRecord> {
        self.create_async_migration_admission_for_owner(
            job_uuid,
            target_index,
            None,
            publication_semantic,
        )
    }

    /// TODO: Document SpoolStore.create_async_migration_admission_for_owner.
    #[cfg(test)]
    pub(crate) fn create_async_migration_admission_for_owner(
        &self,
        job_uuid: Uuid,
        target_index: &str,
        authenticated_app_id: Option<&str>,
        publication_semantic: AsyncMigrationPublicationSemantic,
    ) -> SpoolResult<MigrationPhaseRecord> {
        self.create_async_migration_admission_for_provider_owner(
            job_uuid,
            target_index,
            authenticated_app_id,
            super::AsyncMigrationSourceProvider::Algolia,
            publication_semantic,
            None,
        )
    }

    pub(crate) fn create_async_migration_admission_for_provider_owner(
        &self,
        job_uuid: Uuid,
        target_index: &str,
        authenticated_app_id: Option<&str>,
        source_provider: super::AsyncMigrationSourceProvider,
        publication_semantic: AsyncMigrationPublicationSemantic,
        replacement_baseline: Option<PublicationStagingBaselineProof>,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let job_dir = self.job_dir(job_uuid);
        if job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        create_private_dir(&job_dir)?;
        let metadata = self.async_migration_metadata(AsyncMigrationMetadataFields {
            replacement_baseline,
            job_uuid,
            target_index,
            authenticated_app_id,
            publication_semantic,
            source_provider,
            operation_kind: AsyncMigrationOperationKind::SourceImport,
            topology: None,
        });
        self.commit_async_migration_metadata(&metadata)?;
        let record = self.initial_migration_phase_record(job_uuid);
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    pub(crate) fn create_bulk_replace_admission_for_owner(
        &self,
        job_uuid: Uuid,
        target_index: &str,
        authenticated_app_id: &str,
        publication_semantic: AsyncMigrationPublicationSemantic,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let job_dir = self.job_dir(job_uuid);
        if job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        create_private_dir(&job_dir)?;
        let metadata = self.async_migration_metadata(AsyncMigrationMetadataFields {
            replacement_baseline: None,
            job_uuid,
            target_index,
            authenticated_app_id: Some(authenticated_app_id),
            publication_semantic,
            source_provider: super::AsyncMigrationSourceProvider::Algolia,
            operation_kind: AsyncMigrationOperationKind::BulkReplace,
            topology: Some(super::MigrationTopology::SingleNodeOnly),
        });
        self.commit_async_migration_metadata(&metadata)?;
        let record = self.initial_migration_phase_record(job_uuid);
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    pub(crate) fn admit_privacy_scrub_intent(
        &self,
        job_uuid: Uuid,
        requested: PrivacyScrubIntent,
    ) -> SpoolResult<PrivacyScrubAdmission> {
        let _root_lock = self.lock_root()?;
        if let Some((existing_job_uuid, existing_intent)) =
            self.find_privacy_scrub_intent_locked(&requested)?
        {
            let phase = self.read_migration_phase(existing_job_uuid)?;
            if privacy_scrub_identity_matches(&existing_intent, &requested) {
                return Ok(PrivacyScrubAdmission::Duplicate {
                    job_uuid: existing_job_uuid,
                    phase,
                    intent: existing_intent,
                });
            }
            return Err(SpoolError::new(SpoolErrorKind::PrivacyScrubIntentCollision));
        }

        let job_dir = self.job_dir(job_uuid);
        if job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        create_private_dir(&job_dir)?;
        let metadata = self.async_migration_metadata(AsyncMigrationMetadataFields {
            replacement_baseline: None,
            job_uuid,
            target_index: &requested.tenant,
            authenticated_app_id: Some(&requested.authenticated_app_id),
            publication_semantic: AsyncMigrationPublicationSemantic::CreateOnly,
            source_provider: super::AsyncMigrationSourceProvider::Algolia,
            operation_kind: AsyncMigrationOperationKind::SourceImport,
            topology: None,
        });
        self.commit_async_migration_metadata(&metadata)?;
        self.commit_privacy_scrub_intent(&requested, job_uuid)?;
        let phase = self.initial_migration_phase_record(job_uuid);
        self.commit_migration_phase(&phase)?;
        Ok(PrivacyScrubAdmission::Created {
            job_uuid,
            phase,
            intent: requested,
        })
    }

    /// TODO: Document SpoolStore.create_async_metadata_only_admission_for_test.
    #[cfg(test)]
    pub(crate) fn create_async_metadata_only_admission_for_test(
        &self,
        job_uuid: Uuid,
        target_index: &str,
        publication_semantic: AsyncMigrationPublicationSemantic,
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let job_dir = self.job_dir(job_uuid);
        if job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        create_private_dir(&job_dir)?;
        let metadata = self.async_migration_metadata(AsyncMigrationMetadataFields {
            replacement_baseline: None,
            job_uuid,
            target_index,
            authenticated_app_id: None,
            publication_semantic,
            source_provider: super::AsyncMigrationSourceProvider::Algolia,
            operation_kind: AsyncMigrationOperationKind::SourceImport,
            topology: None,
        });
        self.commit_async_migration_metadata(&metadata)
    }

    fn async_migration_metadata(
        &self,
        fields: AsyncMigrationMetadataFields<'_>,
    ) -> AsyncMigrationMetadata {
        AsyncMigrationMetadata {
            job_uuid: fields.job_uuid,
            source_provider: fields.source_provider,
            operation_kind: fields.operation_kind,
            target_index: fields.target_index.to_string(),
            topology: fields.topology,
            publication_semantic: fields.publication_semantic,
            replacement_baseline: fields.replacement_baseline,
            authenticated_app_id: fields.authenticated_app_id.map(str::to_owned),
            publication_transaction_id: None,
            expected_publication_generation: None,
        }
    }

    /// TODO: Document SpoolStore.recover_async_admissions.
    pub(crate) fn recover_async_admissions(&self) -> SpoolResult<Vec<Uuid>> {
        let _root_lock = self.lock_root()?;
        let mut cleaned = Vec::new();
        for job_uuid in self.job_uuids()? {
            if !self.async_migration_metadata_path(job_uuid).exists() {
                continue;
            }
            let job_lock = self.lock_job(job_uuid)?;
            self.read_async_migration_metadata(job_uuid)?;
            let committed = self.migration_phase_path(job_uuid).exists();
            drop(job_lock);
            if !committed {
                fs::remove_dir_all(self.job_dir(job_uuid))?;
                cleaned.push(job_uuid);
            }
        }
        if !cleaned.is_empty() {
            sync_dir(&self.root.join(JOBS_DIR))?;
        }
        Ok(cleaned)
    }

    pub(super) fn record_pending_import_batch(
        &self,
        job_uuid: Uuid,
        pending: &super::document_write::PendingImportCheckpoint,
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        self.read_migration_phase(job_uuid)?;
        write_atomic(
            &self.job_dir(job_uuid),
            PENDING_IMPORT_BATCH_FILE,
            &serde_json::to_vec(pending)
                .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?,
        )
    }

    pub(super) fn pending_import_batch(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<Option<super::document_write::PendingImportCheckpoint>> {
        let bytes = match fs::read(self.job_dir(job_uuid).join(PENDING_IMPORT_BATCH_FILE)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let pending: super::document_write::PendingImportCheckpoint =
            serde_json::from_slice(&bytes)
                .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        if pending.batch.batch_number == 0 || pending.batch.task_id.is_some_and(|id| id <= 0) {
            return Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt));
        }
        use flapjack::index::manager::publication::{PublicationTarget, PublicationTransactionId};
        PublicationTarget::new(pending.target.as_str())
            .and_then(|_| PublicationTransactionId::new(pending.transaction_id.as_str()))
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        Ok(Some(pending))
    }

    pub(super) fn clear_pending_import_batch(&self, job_uuid: Uuid) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        match fs::remove_file(self.job_dir(job_uuid).join(PENDING_IMPORT_BATCH_FILE)) {
            Ok(()) => sync_dir(&self.job_dir(job_uuid)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn initial_migration_phase_record(&self, job_uuid: Uuid) -> MigrationPhaseRecord {
        let now = self.now();
        MigrationPhaseRecord {
            failure_diagnostics: Vec::new(),
            job_uuid,
            phase: MigrationPhase::Submitted,
            disposition: MigrationDisposition::Running,
            cancel_requested: false,
            export_progress: None,
            created_at: now,
            updated_at: now,
            terminal_at: None,
            import_outcome: None,
        }
    }

    /// TODO: Document SpoolStore.read_migration_phase.
    pub(crate) fn read_migration_phase(&self, job_uuid: Uuid) -> SpoolResult<MigrationPhaseRecord> {
        let bytes = match fs::read(self.migration_phase_path(job_uuid)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SpoolError::new(SpoolErrorKind::JobNotFound));
            }
            Err(error) => return Err(SpoolError::from(error)),
        };
        let mut record: MigrationPhaseRecord = serde_json::from_slice(&bytes)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        // A structurally valid record whose embedded UUID does not match the
        // directory it was resolved from is semantically corrupt: returning it
        // would let a mutation resolve its write directory from a foreign UUID.
        if record.job_uuid != job_uuid {
            return Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt));
        }
        // The manifest counters are the single owner of export progress. When
        // the export is still accumulating, reconcile from them so a crash
        // between the manifest and phase writes can never leave restart-readable
        // status permanently under-reporting an accepted export.
        self.reconcile_export_progress(&mut record)?;
        Ok(record)
    }

    /// TODO: Document SpoolStore.read_async_migration_metadata.
    pub(crate) fn read_async_migration_metadata(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<AsyncMigrationMetadata> {
        let bytes = match fs::read(self.async_migration_metadata_path(job_uuid)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SpoolError::new(SpoolErrorKind::JobNotFound));
            }
            Err(error) => return Err(SpoolError::from(error)),
        };
        let metadata: AsyncMigrationMetadata = serde_json::from_slice(&bytes)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        if metadata.job_uuid != job_uuid {
            return Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt));
        }
        Ok(metadata)
    }

    pub(crate) fn read_privacy_scrub_intent(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<PrivacyScrubIntent> {
        let bytes = match fs::read(self.privacy_scrub_intent_path(job_uuid)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SpoolError::new(SpoolErrorKind::JobNotFound));
            }
            Err(error) => return Err(SpoolError::from(error)),
        };
        let intent: PrivacyScrubIntent = serde_json::from_slice(&bytes)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        if intent.kind != "privacy_scrub_intent" {
            return Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt));
        }
        Ok(intent)
    }

    pub(crate) fn read_privacy_scrub_intent_if_exists(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<Option<PrivacyScrubIntent>> {
        match self.read_privacy_scrub_intent(job_uuid) {
            Ok(intent) => Ok(Some(intent)),
            Err(error) if error.kind() == SpoolErrorKind::JobNotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn find_privacy_scrub_intent_locked(
        &self,
        requested: &PrivacyScrubIntent,
    ) -> SpoolResult<Option<(Uuid, PrivacyScrubIntent)>> {
        let mut intents = Vec::new();
        for candidate in self.job_uuids()? {
            let Some(intent) = self.read_privacy_scrub_intent_if_exists(candidate)? else {
                continue;
            };
            intents.push((candidate, intent));
        }
        for (candidate, intent) in &intents {
            if intent.authenticated_app_id == requested.authenticated_app_id
                && intent.scrub_id == requested.scrub_id
            {
                return Ok(Some((*candidate, intent.clone())));
            }
        }
        for (_candidate, intent) in &intents {
            if intent.scrub_id == requested.scrub_id
                && intent.authenticated_app_id != requested.authenticated_app_id
            {
                return Err(SpoolError::new(SpoolErrorKind::PrivacyScrubIntentCollision));
            }
        }
        for (_candidate, intent) in &intents {
            if privacy_scrub_identity_without_id_matches(intent, requested) {
                return Err(SpoolError::new(SpoolErrorKind::PrivacyScrubIntentCollision));
            }
        }
        Ok(None)
    }

    pub(crate) fn read_async_migration_metadata_if_exists(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<Option<AsyncMigrationMetadata>> {
        match self.read_async_migration_metadata(job_uuid) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error) if error.kind() == SpoolErrorKind::JobNotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub(crate) fn record_async_publication_transaction_if_present(
        &self,
        job_uuid: Uuid,
        transaction_id: PublicationTransactionId,
    ) -> SpoolResult<()> {
        self.record_async_publication_receipt_if_present(job_uuid, transaction_id, None)
    }

    pub(crate) fn record_async_publication_receipt_if_present(
        &self,
        job_uuid: Uuid,
        transaction_id: PublicationTransactionId,
        expected_generation: Option<PublicationGenerationEvidence>,
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let Some(mut metadata) = self.read_async_migration_metadata_if_exists(job_uuid)? else {
            return Ok(());
        };
        metadata.publication_transaction_id = Some(transaction_id);
        metadata.expected_publication_generation = expected_generation;
        self.commit_async_migration_metadata(&metadata)
    }

    /// TODO: Document SpoolStore.transition_migration_phase.
    pub(crate) fn transition_migration_phase(
        &self,
        job_uuid: Uuid,
        phase: MigrationPhase,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut record = self.read_migration_phase(job_uuid)?;
        if record.disposition != MigrationDisposition::Running || record.terminal_at.is_some() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        if !record.phase.can_advance_to(phase) {
            return Err(SpoolError::new(SpoolErrorKind::InvalidPhaseTransition));
        }
        record.phase = phase;
        record.updated_at = self.now();
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    /// TODO: Document SpoolStore.request_migration_cancel.
    #[cfg(test)]
    pub(crate) fn request_migration_cancel(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut record = self.read_migration_phase(job_uuid)?;
        if record.cancel_requested {
            return Ok(record);
        }
        if record.disposition != MigrationDisposition::Running || record.terminal_at.is_some() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        record.cancel_requested = true;
        record.updated_at = self.now();
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    /// TODO: Document SpoolStore.request_async_migration_cancel.
    pub(crate) fn request_async_migration_cancel(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<MigrationCancelRequest> {
        let _root_lock = self.lock_root()?;
        if !self.migration_phase_path(job_uuid).exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobNotFound));
        }
        let _job_lock = self.lock_job(job_uuid)?;
        let mut record = self.read_migration_phase(job_uuid)?;
        if record.disposition != MigrationDisposition::Running || record.terminal_at.is_some() {
            return Ok(MigrationCancelRequest::Requested(record));
        }
        if record.cancel_requested {
            return Ok(MigrationCancelRequest::Requested(record));
        }
        if self.async_publication_is_too_late_to_cancel(job_uuid, &record)? {
            return Ok(MigrationCancelRequest::TooLate(record));
        }
        record.cancel_requested = true;
        record.updated_at = self.now();
        self.commit_migration_phase(&record)?;
        Ok(MigrationCancelRequest::Requested(record))
    }

    /// TODO: Document SpoolStore.async_publication_is_too_late_to_cancel.
    fn async_publication_is_too_late_to_cancel(
        &self,
        job_uuid: Uuid,
        record: &MigrationPhaseRecord,
    ) -> SpoolResult<bool> {
        if record.phase != MigrationPhase::Activating {
            return Ok(false);
        }
        let Some(metadata) = self.read_async_migration_metadata_if_exists(job_uuid)? else {
            return Ok(false);
        };
        let Some(transaction_id) = metadata.publication_transaction_id.as_ref() else {
            return Ok(false);
        };
        let data_root = self
            .root
            .parent()
            .ok_or_else(|| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        let target = PublicationTarget::new(metadata.target_index)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        let paths = PublicationPaths::new(data_root, &target, transaction_id);
        Ok(paths.journal.exists())
    }

    pub(crate) fn cancel_requested(&self, job_uuid: Uuid) -> SpoolResult<bool> {
        let record = self.read_migration_phase(job_uuid)?;
        Ok(record.cancel_requested)
    }

    pub(crate) fn succeed_migration(
        &self,
        job_uuid: Uuid,
        import_outcome: Option<MigrationImportOutcome>,
    ) -> SpoolResult<MigrationPhaseRecord> {
        self.settle_migration(
            job_uuid,
            MigrationDisposition::Succeeded,
            import_outcome,
            Vec::new(),
        )
    }

    pub(crate) fn record_import_outcome(
        &self,
        job_uuid: Uuid,
        import_outcome: MigrationImportOutcome,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut record = self.read_migration_phase(job_uuid)?;
        if record.disposition != MigrationDisposition::Running || record.terminal_at.is_some() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        if record.phase != MigrationPhase::Activating {
            return Err(SpoolError::new(SpoolErrorKind::InvalidPhaseTransition));
        }
        record.import_outcome = Some(import_outcome);
        record.updated_at = self.now();
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    pub(crate) fn fail_migration(&self, job_uuid: Uuid) -> SpoolResult<MigrationPhaseRecord> {
        self.fail_migration_with_diagnostics(job_uuid, Vec::new())
    }

    pub(crate) fn cancel_migration(&self, job_uuid: Uuid) -> SpoolResult<MigrationPhaseRecord> {
        self.settle_migration(job_uuid, MigrationDisposition::Cancelled, None, Vec::new())
    }

    pub(crate) fn fail_migration_with_diagnostics(
        &self,
        job_uuid: Uuid,
        diagnostics: Vec<MigrationImportWarning>,
    ) -> SpoolResult<MigrationPhaseRecord> {
        self.settle_migration(job_uuid, MigrationDisposition::Failed, None, diagnostics)
    }

    /// TODO: Document SpoolStore.settle_migration.
    fn settle_migration(
        &self,
        job_uuid: Uuid,
        disposition: MigrationDisposition,
        import_outcome: Option<MigrationImportOutcome>,
        diagnostics: Vec<MigrationImportWarning>,
    ) -> SpoolResult<MigrationPhaseRecord> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut record = self.read_migration_phase(job_uuid)?;
        if record.disposition == disposition && record.terminal_at.is_some() {
            return Ok(record);
        }
        if record.disposition != MigrationDisposition::Running || record.terminal_at.is_some() {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }
        // Success is the activation fence: it may only be recorded once the
        // destination is being activated, never straight from an earlier phase.
        // The import outcome may be snapshotted slightly earlier, but only a
        // succeeded terminal settlement is allowed to retain it.
        if disposition == MigrationDisposition::Succeeded
            && record.phase != MigrationPhase::Activating
        {
            return Err(SpoolError::new(SpoolErrorKind::InvalidPhaseTransition));
        }
        let now = self.now();
        record.disposition = disposition;
        record.failure_diagnostics = if disposition == MigrationDisposition::Failed {
            diagnostics
        } else {
            Vec::new()
        };
        if disposition == MigrationDisposition::Cancelled {
            record.cancel_requested = true;
        }
        if disposition == MigrationDisposition::Succeeded {
            if let Some(import_outcome) = import_outcome {
                record.import_outcome = Some(import_outcome);
            }
        } else {
            record.import_outcome = None;
        }
        record.updated_at = now;
        record.terminal_at = Some(now);
        self.commit_migration_phase(&record)?;
        Ok(record)
    }

    /// Admit a fresh export for an already-submitted job, or recover an admission
    /// that a crash interrupted between its two atomic writes.
    ///
    /// Admission spans two files — the durable phase record and `manifest.json` —
    /// which cannot be written atomically together. Rather than pick an ordering
    /// with an unrecoverable crash window, this operation is idempotent: it drives
    /// the job toward the single admitted state (phase `Exporting` paired with a
    /// live manifest) no matter where a prior attempt stopped, so restarting the
    /// same UUID always completes admission instead of failing closed.
    pub(crate) fn create_export(
        &self,
        job_uuid: Uuid,
        source_identity_digest: &str,
        denominators: ResourceDenominators,
    ) -> SpoolResult<PublicExportView> {
        validate_source_identity_digest(source_identity_digest)?;
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let job_dir = self.job_dir(job_uuid);
        if !job_dir.exists() {
            return Err(SpoolError::new(SpoolErrorKind::JobNotFound));
        }
        let mut phase_record = self.read_migration_phase(job_uuid)?;
        // Only a running submission or an interrupted admission may (re)create the
        // export manifest. Anything past export, or already terminal, is closed.
        if phase_record.disposition != MigrationDisposition::Running
            || phase_record.terminal_at.is_some()
            || !matches!(
                phase_record.phase,
                MigrationPhase::Submitted | MigrationPhase::Exporting
            )
        {
            return Err(SpoolError::new(SpoolErrorKind::JobTerminal));
        }

        // A durable manifest means admission already published this export; adopt
        // it idempotently rather than mint a second identity, and reconcile the
        // phase forward in case a crash interrupted the record refresh.
        if let Some(manifest) = self.read_manifest_if_exists(job_uuid)? {
            if manifest.source_identity_digest != source_identity_digest {
                return Err(SpoolError::new(SpoolErrorKind::SourceIdentityMismatch));
            }
            self.admit_export_phase(&mut phase_record, &manifest)?;
            return Ok(public_view(&manifest));
        }

        // No manifest yet: a fresh admission, or completion of one interrupted
        // after the phase advanced but before the manifest became durable. Advance
        // the phase first so a crash before the manifest write leaves a retryable
        // Exporting record, then publish the manifest.
        let now = self.now();
        let manifest = SpoolManifest {
            job_uuid,
            spool_format_version: SPOOL_FORMAT_VERSION,
            public_handle: new_handle(),
            checkpoint_handle: new_handle(),
            created_at: now,
            expires_at: now + Duration::seconds(self.limits.retention_seconds),
            lifecycle: LifecycleState::Running,
            source_identity_digest: source_identity_digest.to_string(),
            limits: self.limits,
            counters: ResourceCounters::default(),
            denominators,
            bytes_committed: 0,
            artifacts: Vec::new(),
            completed_objects: SidecarManifest::default(),
            completed_rules: SidecarManifest::default(),
            completed_synonyms: SidecarManifest::default(),
            resource_completions: ResourceCompletions::default(),
            deleted_at: None,
        };
        self.admit_export_phase(&mut phase_record, &manifest)?;
        self.commit_manifest_file(&manifest)?;
        Ok(public_view(&manifest))
    }

    /// Drive a phase record to the admitted export state (`Exporting` with the
    /// manifest's labeled export progress). Idempotent: a record already at that
    /// state is left untouched so re-admission never spuriously rewrites it.
    fn admit_export_phase(
        &self,
        phase_record: &mut MigrationPhaseRecord,
        manifest: &SpoolManifest,
    ) -> SpoolResult<()> {
        let progress = export_progress(manifest);
        if phase_record.phase == MigrationPhase::Exporting
            && phase_record.export_progress == Some(progress)
        {
            return Ok(());
        }
        phase_record.phase = MigrationPhase::Exporting;
        phase_record.updated_at = self.now();
        phase_record.export_progress = Some(progress);
        self.commit_migration_phase(phase_record)
    }

    /// Return a job's opaque public and checkpoint handles by UUID so callers
    /// that already hold the UUID can surface resume handles without a scan.
    pub(crate) fn handles(&self, job_uuid: Uuid) -> SpoolResult<(String, String)> {
        let _root_lock = self.lock_root()?;
        let manifest = self.read_manifest(job_uuid)?;
        Ok((manifest.public_handle, manifest.checkpoint_handle))
    }

    #[cfg(test)]
    pub(crate) fn public_view(&self, handle: &str) -> SpoolResult<PublicExportView> {
        let _root_lock = self.lock_root()?;
        for job_uuid in self.job_uuids()? {
            let Some(manifest) = self.read_manifest_if_exists(job_uuid)? else {
                continue;
            };
            if manifest.public_handle == handle {
                return Ok(public_view(&manifest));
            }
        }
        Err(SpoolError::new(SpoolErrorKind::PublicHandleNotFound))
    }

    #[cfg(test)]
    pub(crate) fn commit_settings(
        &self,
        job_uuid: Uuid,
        bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact(job_uuid, ArtifactKind::Settings, bytes, item_count)
    }

    #[cfg(test)]
    pub(crate) fn commit_document_page(
        &self,
        job_uuid: Uuid,
        bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact(job_uuid, ArtifactKind::DocumentPage, bytes, item_count)
    }

    #[cfg(test)]
    pub(crate) fn commit_rules_page(
        &self,
        job_uuid: Uuid,
        bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact(job_uuid, ArtifactKind::RulesPage, bytes, item_count)
    }

    #[cfg(test)]
    pub(crate) fn commit_synonyms_page(
        &self,
        job_uuid: Uuid,
        bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact(job_uuid, ArtifactKind::SynonymsPage, bytes, item_count)
    }

    /// Persist one derived source's settings as a durable configuration
    /// artifact. This function and [`AcceptedSpoolReader::replica_settings`] are
    /// the only owners of the on-disk derived-configuration record shape.
    pub(crate) fn commit_derived_source_settings(
        &self,
        job_uuid: Uuid,
        source_name: &str,
        settings: &serde_json::Value,
    ) -> SpoolResult<()> {
        let record = serde_json::json!({
            DERIVED_SOURCE_NAME_FIELD: source_name,
            DERIVED_SOURCE_SETTINGS_FIELD: settings,
        });
        let bytes = serde_json::to_vec(&record)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        self.commit_artifact(
            job_uuid,
            ArtifactKind::Config,
            &bytes,
            DERIVED_SOURCE_SETTINGS_ITEM_COUNT,
        )
    }

    #[cfg(test)]
    pub(crate) fn commit_config_file(
        &self,
        job_uuid: Uuid,
        compressed_bytes: &[u8],
        decompressed_bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact_payload(
            job_uuid,
            ArtifactKind::Config,
            compressed_bytes,
            decompressed_bytes.len() as u64,
            item_count,
        )
    }

    pub(crate) fn commit_artifact(
        &self,
        job_uuid: Uuid,
        kind: ArtifactKind,
        bytes: &[u8],
        item_count: u64,
    ) -> SpoolResult<()> {
        self.commit_artifact_payload(job_uuid, kind, bytes, bytes.len() as u64, item_count)
    }

    /// TODO: Document SpoolStore.commit_artifact_payload.
    fn commit_artifact_payload(
        &self,
        job_uuid: Uuid,
        kind: ArtifactKind,
        bytes: &[u8],
        decompressed: u64,
        item_count: u64,
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut manifest = self.read_manifest(job_uuid)?;
        self.ensure_writable(&manifest)?;
        ensure_resource_incomplete(&manifest, kind)?;
        let compressed = bytes.len() as u64;
        self.validate_artifact_limits(&manifest, kind, compressed, decompressed, item_count)?;

        let artifact = ArtifactManifest {
            kind,
            state: ArtifactState::Staged,
            temp_path: format!("{TEMP_PREFIX}{}-{}.tmp", kind.prefix(), Uuid::new_v4()),
            final_path: format!("{}-{}.bin", kind.prefix(), Uuid::new_v4()),
            compressed_bytes: compressed,
            decompressed_bytes: decompressed,
            item_count,
            digest: hex_digest(bytes),
        };
        validate_relative(&artifact.temp_path)?;
        validate_relative(&artifact.final_path)?;
        manifest.artifacts.push(artifact.clone());
        self.commit_manifest(&manifest)?;

        match self.write_and_publish_artifact(job_uuid, &artifact, bytes) {
            Ok(()) => {
                let mut manifest = self.read_manifest(job_uuid)?;
                if let Some(staged) = manifest
                    .artifacts
                    .iter_mut()
                    .find(|entry| entry.final_path == artifact.final_path)
                {
                    staged.state = ArtifactState::Visible;
                }
                manifest.bytes_committed += compressed;
                manifest.counters.add(kind, item_count);
                self.commit_manifest(&manifest)
            }
            Err(error) => {
                let _ = self.remove_artifact_paths(job_uuid, &artifact);
                let _ = self.remove_manifest_artifact(job_uuid, &artifact.final_path);
                Err(error)
            }
        }
    }

    /// TODO: Document SpoolStore.mark_completed_object_ids.
    #[cfg(test)]
    pub(crate) fn mark_completed_object_ids(
        &self,
        job_uuid: Uuid,
        object_ids: &[&str],
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut manifest = self.read_manifest(job_uuid)?;
        self.ensure_writable(&manifest)?;
        let path = self.completed_sidecar_path(job_uuid);
        let existing = self.completed_object_ids_from_manifest(job_uuid, &manifest)?;
        for object_id in object_ids {
            validate_completed_resource_id(object_id)?;
        }
        let mut next = existing.clone();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        file.set_len(manifest.completed_objects.length)?;
        file.seek(io::SeekFrom::Start(manifest.completed_objects.length))?;
        for object_id in object_ids {
            if !next.iter().any(|completed| completed == object_id) {
                writeln!(file, "{object_id}")?;
                next.push((*object_id).to_string());
            }
        }
        file.sync_all()?;
        let metadata = file.metadata()?;
        drop(file);
        let bytes = fs::read(&path)?;
        manifest.completed_objects = SidecarManifest {
            generation: manifest.completed_objects.generation + 1,
            length: metadata.len(),
            digest: hex_digest(&bytes),
            count: next.len() as u64,
        };
        self.commit_manifest(&manifest)
    }

    #[cfg(test)]
    pub(crate) fn is_object_completed(&self, job_uuid: Uuid, object_id: &str) -> SpoolResult<bool> {
        Ok(self
            .completed_object_ids(job_uuid)?
            .iter()
            .any(|completed| completed == object_id))
    }

    #[cfg(test)]
    pub(crate) fn completed_object_ids(&self, job_uuid: Uuid) -> SpoolResult<Vec<String>> {
        let manifest = self.read_manifest(job_uuid)?;
        self.completed_object_ids_from_manifest(job_uuid, &manifest)
    }

    /// TODO: Document SpoolStore.completed_object_ids_from_manifest.
    #[cfg(test)]
    fn completed_object_ids_from_manifest(
        &self,
        job_uuid: Uuid,
        manifest: &SpoolManifest,
    ) -> SpoolResult<Vec<String>> {
        self.completed_resource_ids_from_manifest(job_uuid, manifest, ObjectResource::Documents)
    }

    /// TODO: Document SpoolStore.delete_export_artifacts.
    pub(crate) fn delete_export_artifacts(
        &self,
        job_uuid: Uuid,
        expected_source_identity_digest: &str,
    ) -> SpoolResult<bool> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut manifest = self.read_manifest(job_uuid)?;
        if manifest.source_identity_digest != expected_source_identity_digest {
            return Ok(false);
        }
        self.delete_manifest_artifacts(&mut manifest)?;
        Ok(true)
    }

    pub(crate) fn delete_export_artifacts_if_present(&self, job_uuid: Uuid) -> SpoolResult<bool> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let Some(mut manifest) = self.read_manifest_if_exists(job_uuid)? else {
            return Ok(false);
        };
        self.delete_manifest_artifacts(&mut manifest)?;
        Ok(true)
    }

    pub(crate) fn delete_job_if_terminal(&self, job_uuid: Uuid) -> SpoolResult<bool> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let job_dir = self.job_dir(job_uuid);
        if !job_dir.exists() {
            return Ok(false);
        }
        let record = self.read_migration_phase(job_uuid)?;
        if record.disposition == MigrationDisposition::Running || record.terminal_at.is_none() {
            return Ok(false);
        }
        fs::remove_dir_all(&job_dir)?;
        sync_dir(&self.root.join(JOBS_DIR))?;
        Ok(true)
    }

    /// TODO: Document SpoolStore.delete_manifest_artifacts.
    fn delete_manifest_artifacts(&self, manifest: &mut SpoolManifest) -> SpoolResult<()> {
        manifest.lifecycle = LifecycleState::Deleting;
        manifest.deleted_at = Some(self.now());
        self.commit_manifest(manifest)?;
        for artifact in visible_artifacts(manifest) {
            let path = self.job_dir(manifest.job_uuid).join(&artifact.final_path);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        let sidecar_path = self.completed_sidecar_path(manifest.job_uuid);
        if sidecar_path.exists() {
            fs::remove_file(sidecar_path)?;
        }
        manifest.artifacts.clear();
        manifest.bytes_committed = 0;
        manifest.counters = ResourceCounters::default();
        manifest.completed_objects = SidecarManifest::default();
        for resource in [ObjectResource::Rules, ObjectResource::Synonyms] {
            let path = self.resource_sidecar_path(manifest.job_uuid, resource);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        manifest.completed_rules = SidecarManifest::default();
        manifest.completed_synonyms = SidecarManifest::default();
        manifest.lifecycle = LifecycleState::Deleted;
        self.commit_manifest(manifest)?;
        sync_dir(&self.job_dir(manifest.job_uuid))?;
        Ok(())
    }

    pub(crate) fn collect_garbage(&self) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let mut job_uuids = self.job_uuids()?;
        job_uuids.sort_unstable();
        for job_uuid in job_uuids {
            if let Err(error) = self.collect_job_garbage(job_uuid) {
                warn_spool_garbage_collection_error(job_uuid, &error);
            }
        }
        Ok(())
    }

    fn collect_job_garbage(&self, job_uuid: Uuid) -> SpoolResult<()> {
        let _job_lock = self.lock_job(job_uuid)?;
        self.clean_store_temp_files(job_uuid)?;
        let Some(mut manifest) = self.read_manifest_if_exists(job_uuid)? else {
            return Ok(());
        };
        if manifest.lifecycle == LifecycleState::Deleted {
            if manifest.expires_at <= self.now() {
                self.write_tombstone(&manifest)?;
            }
            return Ok(());
        }
        if manifest.lifecycle == LifecycleState::Interrupted {
            if manifest.expires_at <= self.now() {
                self.delete_manifest_artifacts(&mut manifest)?;
            }
            return Ok(());
        }
        if self.phase_allows_payload_reclamation(job_uuid)? {
            self.delete_manifest_artifacts(&mut manifest)?;
        }
        Ok(())
    }

    fn phase_allows_payload_reclamation(&self, job_uuid: Uuid) -> SpoolResult<bool> {
        let record = self.read_migration_phase(job_uuid)?;
        match (record.disposition, record.terminal_at) {
            (MigrationDisposition::Running, None) => Ok(false),
            (MigrationDisposition::Running, Some(_)) => {
                Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt))
            }
            (MigrationDisposition::Succeeded, Some(_)) => Ok(true),
            (MigrationDisposition::Failed | MigrationDisposition::Cancelled, Some(terminal_at)) => {
                Ok(self.now() >= self.retention_deadline(terminal_at)?)
            }
            (
                MigrationDisposition::Succeeded
                | MigrationDisposition::Failed
                | MigrationDisposition::Cancelled,
                None,
            ) => Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt)),
        }
    }

    fn retention_deadline(&self, terminal_at: DateTime<Utc>) -> SpoolResult<DateTime<Utc>> {
        let retention = Duration::try_seconds(self.limits.retention_seconds)
            .ok_or_else(|| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        terminal_at
            .checked_add_signed(retention)
            .ok_or_else(|| SpoolError::new(SpoolErrorKind::ManifestCorrupt))
    }

    /// TODO: Document SpoolStore.recover.
    pub(crate) fn recover(&self) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        for job_uuid in self.job_uuids()? {
            let _job_lock = self.lock_job(job_uuid)?;
            let Some(mut manifest) = self.read_manifest_if_exists(job_uuid)? else {
                continue;
            };
            let before = manifest.clone();
            self.recover_artifacts(job_uuid, &mut manifest)?;
            self.recover_resource_sidecar(job_uuid, &manifest, ObjectResource::Documents)?;
            self.recover_resource_sidecar(job_uuid, &manifest, ObjectResource::Rules)?;
            self.recover_resource_sidecar(job_uuid, &manifest, ObjectResource::Synonyms)?;
            if manifest != before {
                self.commit_manifest(&manifest)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn manifest_json(&self, job_uuid: Uuid) -> SpoolResult<String> {
        fs::read_to_string(self.manifest_path(job_uuid)).map_err(SpoolError::from)
    }

    /// Rewrites the durable manifest as one written before `spool_format_version`
    /// existed, so upgrade paths can be proved against a real legacy artifact.
    #[cfg(test)]
    pub(crate) fn downgrade_manifest_to_legacy_format_for_test(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<()> {
        let path = self.manifest_path(job_uuid);
        let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
        manifest
            .as_object_mut()
            .ok_or_else(|| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?
            .remove("spool_format_version");
        fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap())?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_migration_phase_commit_for_test(
        &self,
        job_uuid: Uuid,
    ) -> SpoolResult<()> {
        fs::write(
            self.job_dir(job_uuid)
                .join(FAIL_NEXT_MIGRATION_PHASE_COMMIT_FILE),
            b"fail",
        )?;
        sync_dir(&self.job_dir(job_uuid))
    }

    #[cfg(test)]
    pub(crate) fn tombstone_json(&self, job_uuid: Uuid) -> SpoolResult<String> {
        fs::read_to_string(self.job_dir(job_uuid).join("tombstone.json")).map_err(SpoolError::from)
    }

    #[cfg(test)]
    pub(crate) fn visible_artifacts(&self, job_uuid: Uuid) -> SpoolResult<Vec<String>> {
        let manifest = self.read_manifest(job_uuid)?;
        Ok(visible_artifacts(&manifest)
            .map(|artifact| artifact.final_path.clone())
            .collect())
    }

    #[cfg(test)]
    pub(crate) fn replace_accepted_document_pages_for_test(
        &self,
        job_uuid: Uuid,
        pages: &[Vec<serde_json::Value>],
    ) -> SpoolResult<()> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut manifest = self.read_manifest(job_uuid)?;
        if manifest.lifecycle != LifecycleState::Accepted {
            return Err(SpoolError::new(SpoolErrorKind::JobNotAccepted));
        }

        let document_artifact_indices = manifest
            .artifacts
            .iter()
            .enumerate()
            .filter_map(|(index, artifact)| {
                (artifact.kind == ArtifactKind::DocumentPage
                    && artifact.state == ArtifactState::Visible)
                    .then_some(index)
            })
            .collect::<Vec<_>>();
        if document_artifact_indices.len() != pages.len() {
            return Err(SpoolError::new(SpoolErrorKind::ManifestCorrupt));
        }

        let job_dir = self.job_dir(job_uuid);
        for (artifact_index, page) in document_artifact_indices.into_iter().zip(pages) {
            let bytes = serde_json::to_vec(page)
                .map_err(|_| SpoolError::new(SpoolErrorKind::ManifestCorrupt))?;
            let artifact = &mut manifest.artifacts[artifact_index];
            validate_relative(&artifact.final_path)?;
            write_atomic(&job_dir, &artifact.final_path, &bytes)?;
            artifact.compressed_bytes = bytes.len() as u64;
            artifact.decompressed_bytes = bytes.len() as u64;
            artifact.item_count = page.len() as u64;
            artifact.digest = hex_digest(&bytes);
        }
        manifest.counters = ResourceCounters::from_visible_artifacts(visible_artifacts(&manifest));
        manifest.bytes_committed = visible_artifacts(&manifest)
            .map(|artifact| artifact.compressed_bytes)
            .sum();
        self.commit_manifest(&manifest)
    }

    pub(crate) fn accepted_artifacts(&self, job_uuid: Uuid) -> SpoolResult<AcceptedSpoolReader> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let manifest = self.read_manifest(job_uuid)?;
        self.build_accepted_reader(job_uuid, &manifest)
    }

    /// TODO: Document SpoolStore.pre_register_artifact_for_test.
    #[cfg(test)]
    pub(crate) fn pre_register_artifact_for_test(
        &self,
        job_uuid: Uuid,
        kind: ArtifactKind,
        content: &str,
    ) -> SpoolResult<StagedArtifactForTest> {
        let _root_lock = self.lock_root()?;
        let _job_lock = self.lock_job(job_uuid)?;
        let mut manifest = self.read_manifest(job_uuid)?;
        let artifact = ArtifactManifest {
            kind,
            state: ArtifactState::Staged,
            temp_path: format!("{TEMP_PREFIX}{}-test.tmp", kind.prefix()),
            final_path: format!("{}-test.bin", kind.prefix()),
            compressed_bytes: content.len() as u64,
            decompressed_bytes: content.len() as u64,
            item_count: 1,
            digest: hex_digest(content.as_bytes()),
        };
        manifest.artifacts.push(artifact.clone());
        self.commit_manifest(&manifest)?;
        Ok(StagedArtifactForTest {
            temp_path: artifact.temp_path,
            final_path: artifact.final_path,
        })
    }

    pub(crate) fn job_dir(&self, job_uuid: Uuid) -> PathBuf {
        self.root.join(JOBS_DIR).join(job_uuid.to_string())
    }

    pub(super) fn migration_phase_path(&self, job_uuid: Uuid) -> PathBuf {
        self.job_dir(job_uuid).join(MIGRATION_PHASE_FILE)
    }

    pub(crate) fn async_migration_metadata_path(&self, job_uuid: Uuid) -> PathBuf {
        self.job_dir(job_uuid).join(ASYNC_MIGRATION_METADATA_FILE)
    }

    pub(crate) fn completed_sidecar_path(&self, job_uuid: Uuid) -> PathBuf {
        self.resource_sidecar_path(job_uuid, ObjectResource::Documents)
    }
}

#[cfg(test)]
fn validate_completed_resource_id(value: &str) -> SpoolResult<()> {
    if value.is_empty() || value.chars().any(|ch| matches!(ch, '\n' | '\r' | '\0')) {
        return Err(SpoolError::new(SpoolErrorKind::InvalidCompletedResourceId));
    }
    Ok(())
}

#[path = "spool_support.rs"]
mod spool_support;
use spool_support::*;

#[path = "spool_transaction.rs"]
mod spool_transaction;
use spool_transaction::*;

#[path = "spool_lifecycle.rs"]
mod spool_lifecycle;
use spool_lifecycle::*;

#[cfg(test)]
#[path = "spool_tests.rs"]
mod spool_tests;
#[cfg(test)]
pub(super) use spool_tests::preview_limit_error;

#[cfg(test)]
#[path = "spool_gc_probe_tests.rs"]
mod spool_gc_probe_tests;

#[cfg(test)]
#[path = "export_resume_tests.rs"]
mod export_resume_tests;

#[cfg(test)]
mod completed_id_security_tests {
    use super::*;
    use chrono::Utc;
    use tempfile::TempDir;

    fn admitted_export_store() -> (TempDir, SpoolStore, Uuid) {
        let tmp = TempDir::new().unwrap();
        let store =
            SpoolStore::new_for_tests(tmp.path(), SpoolLimits::default(), Utc::now(), u64::MAX)
                .unwrap();
        let job_uuid = Uuid::new_v4();
        store.create_migration_phase(job_uuid).unwrap();
        store
            .create_export(
                job_uuid,
                &"a".repeat(64),
                ResourceDenominators {
                    settings: 0,
                    documents: 0,
                    rules: 0,
                    synonyms: 0,
                    config: 0,
                },
            )
            .unwrap();
        (tmp, store, job_uuid)
    }

    #[test]
    fn completed_object_ids_reject_control_delimited_ids() {
        let (_tmp, store, job_uuid) = admitted_export_store();

        let error = store
            .mark_completed_object_ids(job_uuid, &["safe-id\nforged-id"])
            .expect_err("newline-delimited object ids must fail closed");

        assert_eq!(error.kind(), SpoolErrorKind::InvalidCompletedResourceId);
        assert!(
            !store.completed_sidecar_path(job_uuid).exists(),
            "failed validation must not leave a completion sidecar behind"
        );
        assert!(
            store.completed_object_ids(job_uuid).unwrap().is_empty(),
            "rejected ids must not poison the completion ledger"
        );
    }
}
