//! Stub summary for engine/src/index/oplog.rs.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(feature = "s3-snapshots")]
#[path = "oplog_ha.rs"]
mod ha_append;
#[cfg(feature = "s3-snapshots")]
pub(crate) use ha_append::AppendedTaskGroup;

#[cfg(test)]
type CommittedSnapshotHook = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(test)]
static COMMITTED_SNAPSHOT_AFTER_BOUND_HOOKS: once_cell::sync::Lazy<
    dashmap::DashMap<String, CommittedSnapshotHook>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);

const SEGMENT_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const OPLOG_DIR: &str = "oplog";
pub(crate) const COMMITTED_SEQ_FILE: &str = "committed_seq";
const OPLOG_TASK_ID_FIELD: &str = "_flapjack_task_id";
const OPLOG_ORIGIN_SEQ_FIELD: &str = "_flapjack_origin_seq";
const TASKLESS_APPEND_INTENT_FILE: &str = ".taskless_append_intent.json";
const TASKLESS_APPEND_COMPLETION_FILE: &str = ".taskless_append_completion.json";
const RETENTION_FLOOR_FILE: &str = ".retention_floor.json";
const TASKLESS_APPEND_INTENT_VERSION: u8 = 1;
const TASKLESS_APPEND_COMPLETION_VERSION: u8 = 2;
const RETENTION_FLOOR_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppendDurability {
    Buffered,
    Synced,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TasklessAppendIntent {
    version: u8,
    generation: u64,
    prior_seq: u64,
    segment_id: u32,
    segment_size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TasklessAppendCompletion {
    version: u8,
    generation: u64,
    #[serde(default)]
    resulting_seq: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RetentionFloor {
    version: u8,
    retained_through: u64,
}

enum TasklessRecoveryState {
    Healthy {
        last_generation: u64,
        sequence_floor: u64,
    },
    Unresolved(TasklessAppendIntent),
}

#[cfg(test)]
type AfterBatchSequenceSnapshotHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
struct AfterBatchSequenceSnapshotHookGuard {
    oplog: std::sync::Arc<OpLog>,
    previous: Option<AfterBatchSequenceSnapshotHook>,
}

#[cfg(test)]
impl Drop for AfterBatchSequenceSnapshotHookGuard {
    fn drop(&mut self) {
        *self.oplog.after_batch_sequence_snapshot.lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
fn set_after_batch_sequence_snapshot_hook_for_test(
    oplog: &std::sync::Arc<OpLog>,
    hook: impl Fn() + Send + Sync + 'static,
) -> AfterBatchSequenceSnapshotHookGuard {
    let mut slot = oplog.after_batch_sequence_snapshot.lock().unwrap();
    AfterBatchSequenceSnapshotHookGuard {
        oplog: std::sync::Arc::clone(oplog),
        previous: slot.replace(std::sync::Arc::new(hook)),
    }
}

#[cfg(test)]
fn run_after_batch_sequence_snapshot_hook_for_test(oplog: &OpLog) {
    let hook = oplog.after_batch_sequence_snapshot.lock().unwrap().clone();
    if let Some(hook) = hook {
        hook();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpLogEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub node_id: String,
    pub tenant_id: String,
    pub op_type: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpLogOrigin {
    pub timestamp_ms: u64,
    pub node_id: String,
    pub origin_seq: Option<u64>,
}

impl OpLogOrigin {
    pub fn new(timestamp_ms: u64, node_id: impl Into<String>) -> Self {
        Self {
            timestamp_ms,
            node_id: node_id.into(),
            origin_seq: None,
        }
    }

    pub fn with_origin_seq(mut self, origin_seq: u64) -> Self {
        self.origin_seq = Some(origin_seq);
        self
    }
}

#[derive(Debug, Clone)]
pub struct OpLogOperation {
    pub op_type: String,
    pub payload: serde_json::Value,
    pub origin: Option<OpLogOrigin>,
}

impl OpLogOperation {
    pub fn local(op_type: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            op_type: op_type.into(),
            payload,
            origin: None,
        }
    }

    pub fn replicated(
        op_type: impl Into<String>,
        payload: serde_json::Value,
        origin: OpLogOrigin,
    ) -> Self {
        Self {
            op_type: op_type.into(),
            payload,
            origin: Some(origin),
        }
    }
}

impl From<(String, serde_json::Value)> for OpLogOperation {
    fn from((op_type, payload): (String, serde_json::Value)) -> Self {
        Self::local(op_type, payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpLogReceipt {
    pub seq: u64,
    pub object_id: Option<String>,
    pub timestamp_ms: u64,
    pub node_id: String,
    pub is_tombstone: bool,
    pub origin_seq: Option<u64>,
    pub effect_digest: Option<[u8; 32]>,
}

const REPLICATION_EFFECT_DIGEST_DOMAIN: &[u8] = b"flapjack-replication-effect\0v1\0";

/// Digest the full accepted upsert body, including its canonical object ID and
/// any vectors, before internal task metadata is injected into the oplog row.
pub fn upsert_effect_digest(document: &crate::types::Document) -> [u8; 32] {
    digest_logical_effect(b"upsert", &document.to_json())
}

/// Digest a delete in a domain distinct from an upsert of the same object ID.
pub fn delete_effect_digest(object_id: &str) -> [u8; 32] {
    digest_logical_effect(b"delete", &serde_json::Value::String(object_id.to_string()))
}

fn digest_logical_effect(domain: &[u8], effect: &serde_json::Value) -> [u8; 32] {
    let canonical = crate::index::utils::canonicalize_json_value(effect);
    let bytes = serde_json::to_vec(&canonical)
        .expect("accepted logical document effects always serialize to JSON");
    let mut digest = Sha256::new();
    digest.update(REPLICATION_EFFECT_DIGEST_DOMAIN);
    digest.update(domain);
    digest.update([0]);
    digest.update(bytes);
    digest.finalize().into()
}

pub(crate) fn operation_effect_digest(
    op_type: &str,
    payload: &serde_json::Value,
) -> Option<[u8; 32]> {
    match op_type {
        "upsert" => payload
            .get("body")
            .and_then(|body| crate::types::Document::from_json(body).ok())
            .map(|document| upsert_effect_digest(&document)),
        "delete" => payload
            .get("objectID")
            .and_then(serde_json::Value::as_str)
            .map(delete_effect_digest),
        _ => None,
    }
}

/// Read the stable source sequence carried inside one document oplog payload.
///
/// This reserved metadata survives destination-local oplog renumbering without
/// expanding the public `OpLogEntry` wire structure. Presence with any JSON
/// type other than an unsigned integer is corrupt replication evidence.
pub fn replication_origin_seq(payload: &serde_json::Value) -> crate::error::Result<Option<u64>> {
    let Some(value) = payload.get(OPLOG_ORIGIN_SEQ_FIELD) else {
        return Ok(None);
    };
    value.as_u64().map(Some).ok_or_else(|| {
        crate::error::FlapjackError::Json(format!(
            "reserved {OPLOG_ORIGIN_SEQ_FIELD} must be an unsigned integer"
        ))
    })
}

fn insert_replication_origin_seq(
    payload: &mut serde_json::Value,
    origin_seq: u64,
) -> crate::error::Result<()> {
    let object = payload.as_object_mut().ok_or_else(|| {
        crate::error::FlapjackError::Json(
            "document oplog payload must be an object before origin metadata insertion".to_string(),
        )
    })?;
    object.insert(
        OPLOG_ORIGIN_SEQ_FIELD.to_string(),
        serde_json::Value::from(origin_seq),
    );
    Ok(())
}

struct AppendedEntries {
    receipts: Vec<OpLogReceipt>,
    rows: Vec<OpLogEntry>,
    last_seq: u64,
}

struct ActiveSegment {
    writer: BufWriter<File>,
    path: PathBuf,
    size: u64,
    id: u32,
    recovery_failure: Option<String>,
}

pub struct OpLog {
    dir: PathBuf,
    tenant_id: String,
    node_id: String,
    current_seq: AtomicU64,
    segment_max_bytes: AtomicU64,
    #[cfg(feature = "s3-snapshots")]
    ha_trim_limit: AtomicU64,
    #[cfg(feature = "s3-snapshots")]
    ha_upload_ceiling: AtomicU64,
    #[cfg(feature = "s3-snapshots")]
    ha_append_checks: std::sync::atomic::AtomicBool,
    #[cfg(feature = "s3-snapshots")]
    ha_pipeline: Mutex<Option<crate::index::ha_log::HaIndexContext>>,
    #[cfg(test)]
    row_syncs: AtomicU64,
    #[cfg(test)]
    after_batch_sequence_snapshot: Mutex<Option<AfterBatchSequenceSnapshotHook>>,
    #[cfg(test)]
    before_committed_mark: Mutex<Option<BeforeCommittedMarkHook>>,
    #[cfg(feature = "s3-snapshots")]
    ha_copy_gate: Option<std::sync::Arc<Mutex<()>>>,
    segment: Mutex<ActiveSegment>,
    // Segment IDs are not sequence numbers. This small in-memory index is
    // rebuilt on open/retraction and maintained while holding the segment lock.
    segment_maxima: Mutex<BTreeMap<u32, u64>>,
    bounded_position: Mutex<Option<(u64, u32, u64)>>,
    #[cfg(test)]
    read_segments: AtomicU64,
    finalization_gate: std::sync::Arc<Semaphore>,
    recovery_required: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
pub(crate) type BeforeCommittedMarkHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
pub(crate) struct BeforeCommittedMarkGuard {
    oplog: std::sync::Arc<OpLog>,
    hook: BeforeCommittedMarkHook,
}

#[cfg(test)]
impl Drop for BeforeCommittedMarkGuard {
    fn drop(&mut self) {
        let mut current = self.oplog.before_committed_mark.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|hook| std::sync::Arc::ptr_eq(hook, &self.hook))
        {
            *current = None;
        }
    }
}

#[derive(Debug)]
pub struct CommittedOpLogSnapshot {
    pub ops: Vec<OpLogEntry>,
    pub current_seq: u64,
    pub oldest_retained_seq: Option<u64>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MalformedRowPolicy {
    Skip,
    Reject,
}

#[cfg(test)]
pub(crate) struct CommittedSnapshotHookGuard {
    tenant_id: String,
}

#[cfg(test)]
impl Drop for CommittedSnapshotHookGuard {
    fn drop(&mut self) {
        COMMITTED_SNAPSHOT_AFTER_BOUND_HOOKS.remove(&self.tenant_id);
    }
}

/// Exclusive authority for allocating and publishing one oplog suffix.
///
/// Lock order is this permit before `segment` and all retraction/retention work.
/// Dropping an uncertified permit poisons ordinary acquisition until recovery
/// proves the retained tail safe.
pub(crate) struct OpLogFinalizationPermit {
    oplog: std::sync::Arc<OpLog>,
    _permit: OwnedSemaphorePermit,
    safe: bool,
    recovery: bool,
}

impl OpLogFinalizationPermit {
    pub(crate) fn advance_committed_seq(
        &self,
        requested: u64,
        applied: impl IntoIterator<Item = u64>,
    ) -> crate::error::Result<u64> {
        if self.recovery {
            return Err(OpLog::recovery_required_error());
        }
        let tenant_path = self.oplog.dir.parent().ok_or_else(|| {
            crate::error::FlapjackError::Io("oplog has no tenant directory".to_string())
        })?;
        let existing = self.oplog.committed_seq()?.unwrap_or(0);
        let current = self.oplog.current_seq();
        if existing > current || requested > current {
            #[cfg(feature = "s3-snapshots")]
            if self.oplog.ha_append_checks_enabled() {
                self.oplog.recovery_required.store(true, Ordering::Release);
            }
            return Err(crate::error::FlapjackError::Io(format!(
                "committed watermark cannot advance beyond oplog tail {current} (existing={existing}, requested={requested})"
            )));
        }
        #[cfg(feature = "s3-snapshots")]
        if self.oplog.ha_append_checks_enabled() {
            self.oplog
                .check_applied_span(existing, requested, applied)?;
        }
        #[cfg(not(feature = "s3-snapshots"))]
        let _ = applied;
        let committed = existing.max(requested);
        #[cfg(any(test, feature = "fault-injection"))]
        crate::index::write_queue::inject_finalization_fault(
            &self.oplog.tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::BeforeCommittedSeqPublication,
        )?;
        #[cfg(test)]
        self.oplog.before_committed_mark_for_test();
        write_committed_seq(tenant_path, committed)?;
        #[cfg(feature = "s3-snapshots")]
        if self.oplog.ha_append_checks_enabled() {
            self.oplog.raise_ha_upload_ceiling(committed)?;
            // NUMBERING may already have raised the row ceiling. Only this
            // durable watermark makes those rows eligible for the uploader.
            if committed > existing {
                if let Some(context) = self.oplog.ha_index_context() {
                    tracing::debug!(target: "flapjack_write_timing", phase="ha_committed_notify",
                        tenant=%self.oplog.tenant_id, generation=%context.generation(), through=committed);
                    context.notify_committed();
                }
            }
        }
        Ok(committed)
    }

    pub(crate) fn mark_safe(&mut self) {
        if self.recovery {
            return;
        }
        self.safe = true;
    }

    /// Withdraw an already granted certification once verification proved the
    /// retained suffix is not durably readable. Ordinary acquisition is poisoned
    /// immediately, and a taskless append is durably returned to the existing
    /// unmatched-intent recovery path so restart retracts the uncertified suffix.
    pub(crate) fn require_recovery(
        &mut self,
        taskless_sequence: Option<u64>,
    ) -> crate::error::Result<()> {
        self.safe = false;
        self.oplog.recovery_required.store(true, Ordering::Release);
        if let Some(sequence) = taskless_sequence {
            self.oplog.preserve_taskless_readback_failure(sequence)?;
        }
        Ok(())
    }

    /// Restore ordinary finalization only after recovery has made the durable
    /// watermark and readable oplog tail agree. Merely holding the recovery
    /// permit is not proof that a failed suffix was replayed or retracted.
    pub(crate) fn mark_recovered(&mut self) -> crate::error::Result<()> {
        if !self.recovery {
            return Err(crate::error::FlapjackError::Io(
                "ordinary finalization permit cannot certify recovery".to_string(),
            ));
        }
        let committed = self.oplog.committed_seq()?.unwrap_or(0);
        let current = self.oplog.current_seq();
        if current != committed {
            return Err(crate::error::FlapjackError::Io(format!(
                "oplog recovery is incomplete: tail={current}, committed_seq={committed}"
            )));
        }
        #[cfg(feature = "s3-snapshots")]
        let ha = self.oplog.ha_append_checks_enabled();
        #[cfg(feature = "s3-snapshots")]
        if ha {
            if self
                .oplog
                .segment
                .lock()
                .unwrap()
                .recovery_failure
                .is_some()
            {
                return Err(OpLog::recovery_required_error());
            }
            self.oplog.raise_ha_upload_ceiling(current)?;
        }
        self.safe = true;
        self.oplog.recovery_required.store(false, Ordering::Release);
        #[cfg(feature = "s3-snapshots")]
        if ha {
            // A live recovery must clear its read guard before waking I/O.
            if let Some(context) = self.oplog.ha_index_context() {
                tracing::debug!(target: "flapjack_write_timing", phase="ha_committed_notify",
                    tenant=%self.oplog.tenant_id, generation=%context.generation(), through=current);
                context.notify_committed();
            }
        }
        Ok(())
    }
}

impl Drop for OpLogFinalizationPermit {
    fn drop(&mut self) {
        if !self.safe {
            self.oplog.recovery_required.store(true, Ordering::Release);
        }
    }
}

fn committed_seq_path(tenant_path: &Path) -> PathBuf {
    tenant_path.join(COMMITTED_SEQ_FILE)
}

fn read_regular_json<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    serde_json::from_slice(&fs::read(path)?)
        .map(Some)
        .map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid recovery evidence at {}: {error}", path.display()),
            )
        })
}

fn taskless_recovery_state(oplog_dir: &Path) -> std::io::Result<TasklessRecoveryState> {
    let intent: Option<TasklessAppendIntent> =
        read_regular_json(&oplog_dir.join(TASKLESS_APPEND_INTENT_FILE))?;
    let completion: Option<TasklessAppendCompletion> =
        read_regular_json(&oplog_dir.join(TASKLESS_APPEND_COMPLETION_FILE))?;
    match (intent, completion) {
        (None, None) => Ok(TasklessRecoveryState::Healthy {
            last_generation: 0,
            sequence_floor: 0,
        }),
        (Some(intent), Some(completion))
            if intent.version == TASKLESS_APPEND_INTENT_VERSION
                && intent.generation == completion.generation =>
        {
            let sequence_floor =
                OpLog::validate_completed_recovery_evidence(oplog_dir, &intent, &completion)?;
            Ok(TasklessRecoveryState::Healthy {
                last_generation: intent.generation,
                sequence_floor,
            })
        }
        (Some(intent), None) if intent.version == TASKLESS_APPEND_INTENT_VERSION => {
            Ok(TasklessRecoveryState::Unresolved(intent))
        }
        (Some(intent), Some(completion))
            if intent.version == TASKLESS_APPEND_INTENT_VERSION
                && matches!(completion.version, 1 | TASKLESS_APPEND_COMPLETION_VERSION) =>
        {
            Ok(TasklessRecoveryState::Unresolved(intent))
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "inconsistent taskless append recovery evidence",
        )),
    }
}

fn write_recovery_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    crate::index::utils::atomic_write(path, &payload)
}

fn read_retention_floor(oplog_dir: &Path) -> std::io::Result<u64> {
    let Some(floor): Option<RetentionFloor> =
        read_regular_json(&oplog_dir.join(RETENTION_FLOOR_FILE))?
    else {
        return Ok(0);
    };
    if floor.version != RETENTION_FLOOR_VERSION {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "unsupported oplog retention floor version {}",
                floor.version
            ),
        ));
    }
    Ok(floor.retained_through)
}

/// Read and validate the durable committed sequence sidecar.
///
/// A missing sidecar is represented as `None` because a crash after the first
/// oplog append and before the first watermark write is a valid recovery state.
/// Existing but unreadable, non-regular, or malformed evidence fails closed.
pub(crate) fn read_checked_committed_seq(tenant_path: &Path) -> std::io::Result<Option<u64>> {
    let path = committed_seq_path(tenant_path);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let contents = std::fs::read_to_string(&path)?;
    let sequence = contents.trim().parse::<u64>().map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} is not a u64 (got {:?}): {error}",
                path.display(),
                contents.trim()
            ),
        )
    })?;
    Ok(Some(sequence))
}

/// Read the durable committed sequence number for a tenant.
///
/// This compatibility reader intentionally maps missing or invalid evidence to
/// zero. Durability-sensitive owners must use [`read_checked_committed_seq`].
pub fn read_committed_seq(tenant_path: &Path) -> u64 {
    read_checked_committed_seq(tenant_path)
        .ok()
        .flatten()
        .unwrap_or(0)
}

/// Strictly read every committed retained oplog entry once for legacy proof recovery.
pub(crate) fn retained_effect_entries(
    tenant_path: &Path,
) -> crate::error::Result<BTreeMap<u64, OpLogEntry>> {
    let oplog_dir = tenant_path.join(OPLOG_DIR);
    if !oplog_dir.is_dir() {
        return Ok(BTreeMap::new());
    }
    let Some(committed_seq) = read_checked_committed_seq(tenant_path)? else {
        return Ok(BTreeMap::new());
    };
    let mut retained = BTreeMap::new();
    for segment in sorted_segment_entries(&oplog_dir)? {
        for line in BufReader::new(File::open(segment.path())?).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let entry: OpLogEntry = serde_json::from_str(&line)
                .map_err(|error| crate::error::FlapjackError::Json(error.to_string()))?;
            if entry.seq > committed_seq {
                continue;
            }
            let sequence = entry.seq;
            if retained.insert(sequence, entry).is_some() {
                return Err(crate::error::FlapjackError::Json(format!(
                    "duplicate retained oplog sequence {sequence}"
                )));
            }
        }
    }
    Ok(retained)
}

/// Persist the durable committed sequence number for a tenant.
pub fn write_committed_seq(tenant_path: &Path, seq: u64) -> std::io::Result<()> {
    if matches!(
        taskless_recovery_state(&tenant_path.join(OPLOG_DIR))?,
        TasklessRecoveryState::Unresolved(_)
    ) {
        return Err(std::io::Error::other(
            "unresolved taskless oplog append blocks committed watermark publication",
        ));
    }
    let path = committed_seq_path(tenant_path);
    fs::create_dir_all(tenant_path)?;
    crate::index::utils::atomic_write(&path, seq.to_string().as_bytes())
}

impl OpLog {
    fn preserve_taskless_readback_failure(&self, sequence: u64) -> crate::error::Result<()> {
        let intent_path = self.dir.join(TASKLESS_APPEND_INTENT_FILE);
        let completion_path = self.dir.join(TASKLESS_APPEND_COMPLETION_FILE);
        let intent: TasklessAppendIntent = read_regular_json(&intent_path)?.ok_or_else(|| {
            crate::error::FlapjackError::Io(
                "taskless readback failure has no durable append intent".into(),
            )
        })?;
        let completion: TasklessAppendCompletion = read_regular_json(&completion_path)?
            .ok_or_else(|| {
                crate::error::FlapjackError::Io(
                    "taskless readback failure has no durable append completion".into(),
                )
            })?;
        let appended_sequence = intent.prior_seq.checked_add(1);
        if intent.version != TASKLESS_APPEND_INTENT_VERSION
            || completion.version != TASKLESS_APPEND_COMPLETION_VERSION
            || completion.resulting_seq != Some(sequence)
            || appended_sequence != Some(sequence)
        {
            return Err(crate::error::FlapjackError::Io(
                "taskless readback failure does not match durable append evidence".into(),
            ));
        }
        if intent.generation == completion.generation {
            self.renew_taskless_intent_before_rollback(&intent)?;
        } else if intent.generation != completion.generation.saturating_add(1) {
            return Err(crate::error::FlapjackError::Io(
                "taskless readback recovery evidence has inconsistent generations".into(),
            ));
        }
        Ok(())
    }

    fn validate_completed_recovery_evidence(
        dir: &Path,
        intent: &TasklessAppendIntent,
        completion: &TasklessAppendCompletion,
    ) -> std::io::Result<u64> {
        let appended_seq = intent.prior_seq.checked_add(1);
        let resulting_seq = match (completion.version, completion.resulting_seq) {
            (1, None) => intent.prior_seq,
            (TASKLESS_APPEND_COMPLETION_VERSION, Some(resulting_seq))
                if resulting_seq == intent.prior_seq || Some(resulting_seq) == appended_seq =>
            {
                resulting_seq
            }
            _ => {
                return Err(Self::invalid_completed_recovery_evidence(
                    "invalid completion",
                ))
            }
        };
        let segment_path = Self::recovery_segment_path(dir, intent)?;
        match fs::symlink_metadata(&segment_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::validate_retired_recovery_boundary(dir, intent, resulting_seq)
            }
            _ => {
                let validated = (|| {
                    Self::validate_recovery_boundary(dir, intent).map_err(|error| {
                        Self::invalid_completed_recovery_evidence(error.to_string())
                    })?;
                    if resulting_seq > intent.prior_seq
                        && !Self::contains_retained_sequence(dir, intent.segment_id, resulting_seq)?
                    {
                        return Err(Self::invalid_completed_recovery_evidence(
                            "completed row is not retained",
                        ));
                    }
                    Ok(resulting_seq)
                })();
                // A completed intent survives later document commits. Trim can
                // retire its segment during prefix validation, after listing,
                // or before listing (which reports a missing row, not ENOENT).
                // Reuse the same committed-watermark proof as initial absence;
                // errors while the segment is still present remain errors.
                if validated.is_err()
                    && matches!(fs::symlink_metadata(&segment_path), Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound)
                {
                    Self::validate_retired_recovery_boundary(dir, intent, resulting_seq)
                } else {
                    validated
                }
            }
        }
    }

    fn validate_retired_recovery_boundary(
        dir: &Path,
        intent: &TasklessAppendIntent,
        resulting_seq: u64,
    ) -> std::io::Result<u64> {
        let has_newer_segment = sorted_segment_entries(dir)?.iter().any(|entry| {
            segment_id_from_path(&entry.path()).is_some_and(|id| id > intent.segment_id)
        });
        if !has_newer_segment {
            return Err(Self::invalid_completed_recovery_evidence(
                "captured segment is missing without a newer retained segment",
            ));
        }
        let tenant_path = dir.parent().ok_or_else(|| {
            Self::invalid_completed_recovery_evidence("oplog has no tenant directory")
        })?;
        let committed_seq = read_checked_committed_seq(tenant_path)?.ok_or_else(|| {
            Self::invalid_completed_recovery_evidence(
                "captured segment is missing without a committed watermark",
            )
        })?;
        if committed_seq < resulting_seq {
            return Err(Self::invalid_completed_recovery_evidence(
                "captured segment was removed before its resulting sequence was committed",
            ));
        }
        Ok(committed_seq)
    }

    fn contains_retained_sequence(
        dir: &Path,
        first_segment: u32,
        sequence: u64,
    ) -> std::io::Result<bool> {
        #[cfg(test)]
        trim_tests::checkpoint(trim_tests::TrimPoint::BeforeListing, dir);
        let entries = sorted_segment_entries(dir)?;
        #[cfg(test)]
        {
            trim_tests::after_listing(&entries);
            trim_tests::checkpoint(trim_tests::TrimPoint::AfterListing, dir);
        }
        // The append holds the segment guard from intent capture through row
        // sync; rotation only advances the id. Older segments cannot contain
        // this row and local retention may remove them after the listing.
        for entry in entries.into_iter().filter(|entry| {
            segment_id_from_path(&entry.path()).is_some_and(|id| id >= first_segment)
        }) {
            #[cfg(test)]
            trim_tests::before_open(&entry.path());
            for line in BufReader::new(File::open(entry.path())?).lines() {
                let line = line?;
                if serde_json::from_str::<OpLogEntry>(&line)
                    .is_ok_and(|entry| entry.seq == sequence)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn invalid_completed_recovery_evidence(message: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid completed taskless append recovery evidence: {message}"),
        )
    }

    fn recovery_segment_path(
        dir: &Path,
        intent: &TasklessAppendIntent,
    ) -> std::io::Result<PathBuf> {
        if intent.segment_id == 0 {
            return Err(Self::invalid_completed_recovery_evidence(
                "taskless append recovery intent has invalid segment id",
            ));
        }
        Ok(dir.join(format!("segment_{:04}.jsonl", intent.segment_id)))
    }

    fn validate_recovery_boundary(
        dir: &Path,
        intent: &TasklessAppendIntent,
    ) -> crate::error::Result<PathBuf> {
        if intent.segment_id == 0 {
            return Err(crate::error::FlapjackError::Io(
                "taskless append recovery intent has invalid segment id".into(),
            ));
        }
        let segment_path = dir.join(format!("segment_{:04}.jsonl", intent.segment_id));
        match fs::symlink_metadata(&segment_path) {
            Ok(metadata)
                if metadata.file_type().is_file() && metadata.len() >= intent.segment_size =>
            {
                Self::validate_recovery_prefix(&segment_path, intent)?;
                Ok(segment_path)
            }
            Ok(_) => Err(crate::error::FlapjackError::Io(
                "taskless append recovery boundary is not a valid segment position".into(),
            )),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && intent.segment_size == 0 =>
            {
                Ok(segment_path)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn validate_recovery_prefix(
        segment_path: &Path,
        intent: &TasklessAppendIntent,
    ) -> crate::error::Result<()> {
        #[cfg(test)]
        trim_tests::checkpoint(
            trim_tests::TrimPoint::BeforePrefixOpen,
            segment_path.parent().unwrap(),
        );
        let file = File::open(segment_path)?;
        let mut prefix = Vec::with_capacity(intent.segment_size as usize);
        file.take(intent.segment_size).read_to_end(&mut prefix)?;
        if prefix.len() as u64 != intent.segment_size
            || (!prefix.is_empty() && !prefix.ends_with(b"\n"))
        {
            return Err(crate::error::FlapjackError::Io(
                "taskless append recovery boundary splits an oplog row".into(),
            ));
        }
        for line in prefix
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let entry: OpLogEntry = serde_json::from_slice(line)
                .map_err(|error| crate::error::FlapjackError::Io(error.to_string()))?;
            if entry.seq > intent.prior_seq {
                return Err(crate::error::FlapjackError::Io(
                    "taskless append recovery boundary contains a newer sequence".into(),
                ));
            }
        }
        Ok(())
    }

    fn recover_unmatched_taskless_append(dir: &Path) -> crate::error::Result<(u64, u64)> {
        let intent = match taskless_recovery_state(dir)? {
            TasklessRecoveryState::Healthy {
                last_generation,
                sequence_floor,
            } => return Ok((last_generation, sequence_floor)),
            TasklessRecoveryState::Unresolved(intent) => intent,
        };
        Self::restore_taskless_append_boundary(dir, &intent)?;
        Ok((intent.generation, intent.prior_seq))
    }

    fn restore_taskless_append_boundary(
        dir: &Path,
        intent: &TasklessAppendIntent,
    ) -> crate::error::Result<u64> {
        // Read fallible retained coordinates before changing any segment bytes.
        let retention_floor = read_retention_floor(dir)?;
        let segment_path = Self::validate_recovery_boundary(dir, intent)?;
        retract_suffix_segments(dir, &segment_path, intent.prior_seq.saturating_add(1))?;
        for entry in sorted_segment_entries(dir)? {
            let Some(segment_id) = segment_id_from_path(&entry.path()) else {
                continue;
            };
            if segment_id > intent.segment_id {
                remove_segment_file(&entry.path())?;
            }
        }
        match segment_path.metadata() {
            Ok(metadata) if metadata.len() >= intent.segment_size => {
                truncate_segment_file(&segment_path, intent.segment_size)?;
            }
            Ok(_) => {
                return Err(crate::error::FlapjackError::Io(
                    "taskless append recovery boundary exceeds segment length".into(),
                ));
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && intent.segment_size == 0 =>
            {
                File::create(&segment_path)?.sync_all()?;
                crate::index::utils::sync_parent_directory(&segment_path)?;
            }
            Err(error) => return Err(error.into()),
        }
        let (max_seq, max_segment_id, _) = Self::scan_existing(dir)?;
        if max_seq > intent.prior_seq || max_segment_id > intent.segment_id {
            return Err(crate::error::FlapjackError::Io(
                "taskless append recovery left an inconsistent oplog suffix".into(),
            ));
        }
        write_recovery_json(
            &dir.join(TASKLESS_APPEND_COMPLETION_FILE),
            &TasklessAppendCompletion {
                version: TASKLESS_APPEND_COMPLETION_VERSION,
                generation: intent.generation,
                resulting_seq: Some(intent.prior_seq),
            },
        )?;
        Ok(retention_floor)
    }

    /// Open or create an operation log rooted at `dir`.
    ///
    /// Creates the directory if it does not exist, scans for existing segments to recover the latest sequence number, and opens the most recent segment file for appending.
    ///
    /// # Arguments
    ///
    /// * `dir` - Directory where segment files are stored.
    /// * `tenant_id` - Tenant identifier stamped on every entry.
    /// * `node_id` - Node identifier stamped on every entry.
    pub fn open(dir: &Path, tenant_id: &str, node_id: &str) -> crate::error::Result<Self> {
        Self::open_with_missing_directory(dir, tenant_id, node_id, true)
    }

    pub(crate) fn open_existing(
        dir: &Path,
        tenant_id: &str,
        node_id: &str,
    ) -> crate::error::Result<Self> {
        Self::open_with_missing_directory(dir, tenant_id, node_id, false)
    }

    fn open_with_missing_directory(
        dir: &Path,
        tenant_id: &str,
        node_id: &str,
        create_missing: bool,
    ) -> crate::error::Result<Self> {
        if create_missing {
            // Only the log's own directory is created. The index directory is
            // owned by index creation; a writer that outlived a DELETE must not
            // bring it back, so its absence (seen by this one call, with no
            // separate check before it) is the missing-index error.
            match fs::create_dir(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !dir.is_dir() {
                        return Err(crate::error::FlapjackError::Io(format!(
                            "oplog path is not a directory: {}",
                            dir.display()
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(crate::error::FlapjackError::TenantNotFound(
                        tenant_id.to_string(),
                    ));
                }
                Err(error) => return Err(error.into()),
            }
            crate::index::utils::sync_parent_directory(dir)?;
        } else if !fs::metadata(dir)?.is_dir() {
            return Err(crate::error::FlapjackError::Io(format!(
                "oplog path is not a directory: {}",
                dir.display()
            )));
        }

        #[cfg(feature = "s3-snapshots")]
        let ha_copy_gate = if std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1") {
            Some(crate::index::snapshot::ha_copy_gate(dir)?)
        } else {
            None
        };
        #[cfg(feature = "s3-snapshots")]
        let _copy_guard = ha_copy_gate
            .as_ref()
            .map(|gate| gate.lock().unwrap_or_else(|poison| poison.into_inner()));

        let (_, recovery_sequence_floor) = Self::recover_unmatched_taskless_append(dir)?;
        #[cfg(feature = "s3-snapshots")]
        if std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1")
            && dir
                .parent()
                .is_some_and(|tenant| tenant.join(crate::index::ha_log::STATE_FILE).is_file())
        {
            repair_unterminated_active_segment(dir)?;
        }
        let retention_sequence_floor = read_retention_floor(dir)?;

        let (scanned_max_seq, max_seg_id, bounds) = Self::scan_existing(dir)?;
        // Retention may durably remove every committed segment. Its sidecar is
        // the affirmative proof that distinguishes that state from a watermark
        // advanced beyond bytes that were never written.
        let max_seq = scanned_max_seq
            .max(recovery_sequence_floor)
            .max(retention_sequence_floor);
        let tenant_path = dir.parent().ok_or_else(|| {
            crate::error::FlapjackError::Io("oplog has no tenant directory".to_string())
        })?;
        let committed_seq = read_checked_committed_seq(tenant_path)?;
        let recovery_required = match committed_seq {
            Some(committed_seq) => max_seq != committed_seq,
            None => max_seq > 0,
        };
        let next_seg_id = if max_seg_id > 0 { max_seg_id } else { 1 };
        let seg_path = dir.join(format!("segment_{:04}.jsonl", next_seg_id));
        let seg_size = seg_path.metadata().map(|m| m.len()).unwrap_or(0);

        let segment_existed = seg_path.exists();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&seg_path)?;
        if !segment_existed {
            file.sync_all()?;
            crate::index::utils::sync_parent_directory(&seg_path)?;
        }

        Ok(OpLog {
            dir: dir.to_path_buf(),
            tenant_id: tenant_id.to_string(),
            node_id: node_id.to_string(),
            current_seq: AtomicU64::new(max_seq),
            segment_max_bytes: AtomicU64::new(SEGMENT_MAX_BYTES),
            #[cfg(feature = "s3-snapshots")]
            ha_trim_limit: AtomicU64::new(0),
            #[cfg(feature = "s3-snapshots")]
            ha_upload_ceiling: AtomicU64::new(committed_seq.unwrap_or(0).min(max_seq)),
            #[cfg(feature = "s3-snapshots")]
            ha_append_checks: std::sync::atomic::AtomicBool::new(
                ha_copy_gate.is_some()
                    && tenant_path.join(crate::index::ha_log::STATE_FILE).is_file(),
            ),
            #[cfg(feature = "s3-snapshots")]
            ha_pipeline: Mutex::new(None),
            #[cfg(test)]
            row_syncs: AtomicU64::new(0),
            #[cfg(test)]
            after_batch_sequence_snapshot: Mutex::new(None),
            #[cfg(test)]
            before_committed_mark: Mutex::new(None),
            #[cfg(feature = "s3-snapshots")]
            ha_copy_gate: ha_copy_gate.clone(),
            segment: Mutex::new(ActiveSegment {
                writer: BufWriter::new(file),
                path: seg_path,
                size: seg_size,
                id: next_seg_id,
                recovery_failure: None,
            }),
            #[cfg(test)]
            read_segments: AtomicU64::new(0),
            segment_maxima: Mutex::new(bounds),
            bounded_position: Mutex::new(None),
            finalization_gate: std::sync::Arc::new(Semaphore::new(1)),
            recovery_required: std::sync::atomic::AtomicBool::new(recovery_required),
        })
    }

    /// Read-only checkpoint ownership; dropping it never marks recovery required.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) async fn acquire_snapshot(&self) -> crate::error::Result<OwnedSemaphorePermit> {
        self.finalization_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Self::recovery_required_error())
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn recovery_required(&self) -> bool {
        self.recovery_required.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn finalization_held_for_test(&self) -> bool {
        self.finalization_gate.available_permits() == 0
    }

    pub(crate) async fn acquire_finalization(
        self: &std::sync::Arc<Self>,
    ) -> crate::error::Result<OpLogFinalizationPermit> {
        if self.recovery_required.load(Ordering::Acquire) {
            return Err(Self::recovery_required_error());
        }
        let permit = self
            .finalization_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Self::recovery_required_error())?;
        if self.recovery_required.load(Ordering::Acquire) {
            return Err(Self::recovery_required_error());
        }
        Ok(OpLogFinalizationPermit {
            oplog: std::sync::Arc::clone(self),
            _permit: permit,
            safe: false,
            recovery: false,
        })
    }

    /// Recovery never waits for a finalization (callers are synchronous). An
    /// active one is a transient state that ends with its batch commit, so the
    /// refusal is the retryable `IndexPaused` (503, Retry-After 1), not a 500.
    pub(crate) fn acquire_recovery(
        self: &std::sync::Arc<Self>,
    ) -> crate::error::Result<OpLogFinalizationPermit> {
        let permit = self
            .finalization_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                crate::error::FlapjackError::IndexPaused(format!(
                    "{}: oplog finalization is still active",
                    self.tenant_id
                ))
            })?;
        Ok(OpLogFinalizationPermit {
            oplog: std::sync::Arc::clone(self),
            _permit: permit,
            safe: false,
            recovery: true,
        })
    }

    #[cfg(test)]
    pub(crate) fn before_committed_mark_hook_for_test(
        self: &std::sync::Arc<Self>,
        hook: BeforeCommittedMarkHook,
    ) -> BeforeCommittedMarkGuard {
        let mut current = self.before_committed_mark.lock().unwrap();
        assert!(current.is_none(), "commit-mark hook already installed");
        *current = Some(std::sync::Arc::clone(&hook));
        BeforeCommittedMarkGuard {
            oplog: std::sync::Arc::clone(self),
            hook,
        }
    }

    #[cfg(test)]
    fn before_committed_mark_for_test(&self) {
        // Release the hook lock before a barrier blocks the native writer.
        let hook = self.before_committed_mark.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn committed_seq(&self) -> crate::error::Result<Option<u64>> {
        let tenant_path = self.dir.parent().ok_or_else(|| {
            crate::error::FlapjackError::Io("oplog has no tenant directory".to_string())
        })?;
        Ok(read_checked_committed_seq(tenant_path)?)
    }

    fn recovery_required_error() -> crate::error::FlapjackError {
        crate::error::FlapjackError::Io(
            "oplog finalization requires durable recovery before new appends".to_string(),
        )
    }

    /// Scan the oplog directory for existing segment files and return the highest sequence number and segment ID found.
    ///
    /// # Returns
    ///
    /// The high-water sequence, maximum segment ID, and segment sequence bounds,
    /// gathered in the same pass. Empty logs return zero high-water marks.
    fn scan_existing(dir: &Path) -> crate::error::Result<(u64, u32, BTreeMap<u32, u64>)> {
        #[cfg(test)]
        BOUND_SCANS.with(|count| count.set(count.get() + 1));
        #[cfg(any(test, feature = "fault-injection"))]
        let mut scanned_rows = 0u64;
        let mut bounds = BTreeMap::new();
        let mut max_seq: u64 = 0;
        let mut max_seg_id: u32 = 0;

        let entries = sorted_segment_entries(dir)?;

        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_str().unwrap_or("");
            if let Some(id_str) = name_str
                .strip_prefix("segment_")
                .and_then(|s| s.strip_suffix(".jsonl"))
            {
                if let Ok(id) = id_str.parse::<u32>() {
                    if id > max_seg_id {
                        max_seg_id = id;
                    }
                }
            }
            let id = segment_id_from_path(&entry.path()).unwrap();
            let mut segment_max = 0;
            let f = File::open(entry.path())?;
            let reader = BufReader::new(f);
            for line in reader.lines() {
                let line = line?;
                if let Ok(entry) = serde_json::from_str::<OpLogEntry>(&line) {
                    #[cfg(any(test, feature = "fault-injection"))]
                    {
                        scanned_rows += 1;
                    }
                    #[cfg(test)]
                    {
                        *SCAN_ROWS.entry(dir.to_path_buf()).or_insert(0) += 1;
                    }
                    segment_max = segment_max.max(entry.seq);
                    if entry.seq > max_seq {
                        max_seq = entry.seq;
                    }
                }
            }
            bounds.insert(id, segment_max);
        }

        #[cfg(any(test, feature = "fault-injection"))]
        if std::env::var("FLAPJACK_HA_TEST_REPORT_OPLOG_SCAN").as_deref() == Ok("1") {
            tracing::info!(rows = scanned_rows, directory = %dir.display(), "HA oplog scan completed");
        }
        Ok((max_seq, max_seg_id, bounds))
    }

    pub fn current_seq(&self) -> u64 {
        self.current_seq.load(Ordering::SeqCst)
    }

    pub fn advance_current_seq_floor(&self, floor: u64) {
        let mut current = self.current_seq.load(Ordering::SeqCst);
        while current < floor {
            match self.current_seq.compare_exchange(
                current,
                floor,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(updated) => current = updated,
            }
        }
    }

    /// Return the sequence number of the oldest retained operation, if any.
    pub fn oldest_seq(&self) -> Option<u64> {
        let mut segment = self.segment.lock().ok()?;
        segment.writer.flush().ok()?;
        self.scan_entries_locked(0, MalformedRowPolicy::Skip)
            .ok()?
            .first()
            .map(|entry| entry.seq)
    }

    /// Append a single operation to the log and return its assigned sequence number.
    ///
    /// Atomically increments the sequence counter, serializes the entry as a JSON line, flushes to disk, and rotates the segment file when it exceeds `SEGMENT_MAX_BYTES`.
    ///
    /// # Arguments
    ///
    /// * `op_type` - Operation kind (e.g. `"upsert"`, `"delete"`).
    /// * `payload` - Arbitrary JSON payload for the operation.
    pub fn append(
        &self,
        op_type: &str,
        payload: serde_json::Value,
        durability: AppendDurability,
    ) -> crate::error::Result<u64> {
        self.append_operations_with_task_id(
            None,
            std::iter::once(OpLogOperation::local(op_type, payload)),
            durability,
        )?
        .first()
        .map(|receipt| receipt.seq)
        .ok_or_else(|| crate::error::FlapjackError::Io("oplog append produced no receipt".into()))
    }

    /// Append multiple operations in a single lock acquisition and return the last assigned sequence number.
    ///
    /// All entries share the same timestamp. The segment is rotated after the batch if the size threshold is exceeded.
    ///
    /// # Arguments
    ///
    /// * `ops` - Slice of `(op_type, payload)` pairs to append.
    pub fn append_batch(&self, ops: &[(String, serde_json::Value)]) -> crate::error::Result<u64> {
        Ok(self
            .append_operations_with_task_id(
                None,
                ops.iter().cloned().map(Into::into),
                AppendDurability::Buffered,
            )?
            .last()
            .map(|receipt| receipt.seq)
            .unwrap_or_else(|| self.current_seq.load(Ordering::SeqCst)))
    }

    pub fn append_batch_for_task(
        &self,
        task_id: &str,
        ops: &[(String, serde_json::Value)],
    ) -> crate::error::Result<Vec<OpLogReceipt>> {
        self.append_operations_with_task_id(
            Some(task_id),
            ops.iter().cloned().map(Into::into),
            AppendDurability::Synced,
        )
    }

    pub fn append_operations_for_task(
        &self,
        task_id: &str,
        ops: Vec<OpLogOperation>,
    ) -> crate::error::Result<Vec<OpLogReceipt>> {
        self.append_operations_with_task_id(Some(task_id), ops, AppendDurability::Synced)
    }

    /// TODO: Document OpLog.append_batch_with_task_id.
    fn append_operations_with_task_id<I>(
        &self,
        task_id: Option<&str>,
        ops: I,
        durability: AppendDurability,
    ) -> crate::error::Result<Vec<OpLogReceipt>>
    where
        I: IntoIterator<Item = OpLogOperation>,
    {
        #[cfg(test)]
        run_after_batch_sequence_snapshot_hook_for_test(self);
        let ops: Vec<_> = ops.into_iter().collect();
        if ops.is_empty() {
            #[cfg(feature = "s3-snapshots")]
            if self.ha_append_checks_enabled() {
                self.check_append_allowed(&self.segment.lock().unwrap())?;
            }
            return Ok(Vec::new());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut seg = self.segment.lock().unwrap();
        self.check_append_allowed(&seg)?;
        let recovery = if task_id.is_none() && durability == AppendDurability::Synced {
            match self.begin_taskless_append(&mut seg) {
                Ok(intent) => Some(intent),
                Err(error) => return self.finish_failed_append(&mut seg, None, error),
            }
        } else {
            None
        };
        let size_before = seg.size;
        let append_result = self.append_entries_locked::<false>(
            &mut seg,
            task_id,
            ops,
            now,
            durability,
            self.current_seq(),
        );
        let AppendedEntries {
            receipts,
            last_seq,
            rows: _rows,
        } = match append_result {
            Ok(result) => result,
            Err(error) => return self.finish_failed_append(&mut seg, recovery, error),
        };
        self.record_segment_maximum(&seg, size_before, last_seq);
        self.current_seq.store(last_seq, Ordering::SeqCst);

        if seg.size >= self.segment_max_bytes.load(Ordering::Relaxed) {
            if let Err(error) = self.rotate_segment_locked(&mut seg) {
                return self.finish_failed_append(&mut seg, recovery, error);
            }
        }
        if let Some(intent) = recovery {
            #[cfg(any(test, feature = "fault-injection"))]
            if let Err(error) = crate::index::write_queue::inject_finalization_fault(
                &self.tenant_id,
                crate::index::write_queue::FinalizationFaultPoint::AfterTasklessOplogRowSyncBeforeCompletion,
            ) {
                return self.finish_failed_append(&mut seg, Some(intent), error);
            }
            if let Err(error) = write_recovery_json(
                &self.dir.join(TASKLESS_APPEND_COMPLETION_FILE),
                &TasklessAppendCompletion {
                    version: TASKLESS_APPEND_COMPLETION_VERSION,
                    generation: intent.generation,
                    resulting_seq: Some(last_seq),
                },
            ) {
                return self.finish_failed_append(&mut seg, Some(intent), error.into());
            }
        }
        Ok(receipts)
    }

    fn append_entries_locked<const CAPTURE_ROWS: bool>(
        &self,
        seg: &mut ActiveSegment,
        task_id: Option<&str>,
        ops: Vec<OpLogOperation>,
        now: u64,
        durability: AppendDurability,
        mut last_seq: u64,
    ) -> crate::error::Result<AppendedEntries> {
        let mut rows = if CAPTURE_ROWS {
            Vec::with_capacity(ops.len())
        } else {
            Vec::new()
        };
        let mut receipts = Vec::with_capacity(ops.len());
        for op in ops {
            last_seq += 1;
            let effect_digest = operation_effect_digest(&op.op_type, &op.payload);
            let mut payload = op.payload;
            let embedded_origin_seq = if effect_digest.is_some() {
                replication_origin_seq(&payload)?
            } else {
                None
            };
            if let (Some(task_id), Some(object)) = (task_id, payload.as_object_mut()) {
                object.insert(
                    OPLOG_TASK_ID_FIELD.to_string(),
                    serde_json::Value::String(task_id.to_string()),
                );
            }
            let (origin, origin_seq) = match op.origin {
                Some(origin) => {
                    let origin_seq = match (origin.origin_seq, embedded_origin_seq) {
                        (Some(explicit), Some(embedded)) if explicit != embedded => {
                            return Err(crate::error::FlapjackError::Json(format!(
                                "replicated oplog origin sequence {explicit} conflicts with embedded sequence {embedded}"
                            )));
                        }
                        (Some(explicit), _) => Some(explicit),
                        (None, embedded) => embedded,
                    };
                    (origin, origin_seq)
                }
                None => (
                    OpLogOrigin {
                        timestamp_ms: now,
                        node_id: self.node_id.clone(),
                        origin_seq: Some(last_seq),
                    },
                    Some(last_seq),
                ),
            };
            if let (Some(_), Some(origin_seq)) = (effect_digest, origin_seq) {
                insert_replication_origin_seq(&mut payload, origin_seq)?;
            }
            let object_id = payload_object_id(&payload).map(std::borrow::Cow::into_owned);
            let is_tombstone = op.op_type == "delete";
            let entry = OpLogEntry {
                seq: last_seq,
                timestamp_ms: origin.timestamp_ms,
                node_id: origin.node_id.clone(),
                tenant_id: self.tenant_id.clone(),
                op_type: op.op_type,
                payload,
            };
            let line = serde_json::to_string(&entry)
                .map_err(|e| crate::error::FlapjackError::Io(e.to_string()))?;
            if task_id.is_none() && durability == AppendDurability::Synced {
                #[cfg(any(test, feature = "fault-injection"))]
                if crate::index::write_queue::finalization_fault_is_armed(
                    &self.tenant_id,
                    crate::index::write_queue::FinalizationFaultPoint::DuringTasklessOplogAppendAfterPartialWrite,
                ) {
                    seg.writer
                        .get_mut()
                        .write_all(&line.as_bytes()[..line.len() / 2])?;
                    self.sync_row_segment(seg)?;
                    crate::index::write_queue::inject_finalization_fault(
                        &self.tenant_id,
                        crate::index::write_queue::FinalizationFaultPoint::DuringTasklessOplogAppendAfterPartialWrite,
                    )?;
                }
                seg.writer.get_mut().write_all(line.as_bytes())?;
                seg.writer.get_mut().write_all(b"\n")?;
            } else {
                seg.writer.write_all(line.as_bytes())?;
                seg.writer.write_all(b"\n")?;
            }
            seg.size += line.len() as u64 + 1;

            #[cfg(any(test, feature = "fault-injection"))]
            if let Err(injected_error) = crate::index::write_queue::inject_finalization_fault(
                &self.tenant_id,
                crate::index::write_queue::FinalizationFaultPoint::DuringOplogAppendAfterPartialDurableWrite,
            ) {
                // This point models EIO/ENOSPC after a task-tagged row reaches
                // durable storage but before current_seq learns about it.
                // Returning only after flush + sync preserves that exact replay
                // hazard without slowing ordinary fault-injection builds.
                seg.writer.flush()?;
                if task_id.is_some() {
                    self.sync_row_segment(seg)?;
                }
                return Err(injected_error);
            }
            if CAPTURE_ROWS {
                rows.push(entry);
            }
            receipts.push(OpLogReceipt {
                seq: last_seq,
                object_id,
                timestamp_ms: origin.timestamp_ms,
                node_id: origin.node_id,
                is_tombstone,
                origin_seq,
                effect_digest,
            });
        }
        seg.writer.flush()?;
        #[cfg(any(test, feature = "fault-injection"))]
        if task_id.is_none() && durability == AppendDurability::Synced {
            crate::index::write_queue::inject_finalization_fault(
                &self.tenant_id,
                crate::index::write_queue::FinalizationFaultPoint::BeforeTasklessOplogRowSync,
            )?;
        }
        if durability == AppendDurability::Synced {
            self.sync_row_segment(seg)?;
        }
        Ok(AppendedEntries {
            receipts,
            rows,
            last_seq,
        })
    }

    fn begin_taskless_append(
        &self,
        segment: &mut ActiveSegment,
    ) -> crate::error::Result<TasklessAppendIntent> {
        let last_generation = match taskless_recovery_state(&self.dir)? {
            TasklessRecoveryState::Healthy {
                last_generation, ..
            } => last_generation,
            TasklessRecoveryState::Unresolved(_) => {
                return Err(crate::error::FlapjackError::Io(
                    "unresolved taskless oplog append blocks another append".into(),
                ));
            }
        };
        segment.writer.flush()?;
        segment.writer.get_ref().sync_all()?;
        crate::index::utils::sync_parent_directory(&segment.path)?;
        let intent = TasklessAppendIntent {
            version: 1,
            generation: last_generation.saturating_add(1),
            prior_seq: self.current_seq.load(Ordering::SeqCst),
            segment_id: segment.id,
            segment_size: segment.writer.get_ref().metadata()?.len(),
        };
        #[cfg(any(test, feature = "fault-injection"))]
        crate::index::write_queue::inject_finalization_fault(
            &self.tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::BeforeTasklessOplogIntentPersistence,
        )?;
        if let Err(error) =
            write_recovery_json(&self.dir.join(TASKLESS_APPEND_INTENT_FILE), &intent)
        {
            let recovery_failure = match taskless_recovery_state(&self.dir) {
                Ok(TasklessRecoveryState::Healthy { .. }) => None,
                Ok(TasklessRecoveryState::Unresolved(_)) => {
                    Some("unresolved taskless oplog append blocks further appends".to_string())
                }
                Err(evidence_error) => Some(format!(
                    "invalid taskless oplog recovery evidence: {evidence_error}"
                )),
            };
            segment.recovery_failure = recovery_failure;
            return Err(error.into());
        }
        Ok(intent)
    }

    fn check_append_allowed(&self, segment: &ActiveSegment) -> crate::error::Result<()> {
        if let Some(error) = &segment.recovery_failure {
            return Err(crate::error::FlapjackError::Io(error.clone()));
        }
        #[cfg(feature = "s3-snapshots")]
        if self.ha_append_checks_enabled() && self.recovery_required.load(Ordering::Acquire) {
            return Err(Self::recovery_required_error());
        }
        Ok(())
    }

    fn sync_row_segment(&self, segment: &ActiveSegment) -> crate::error::Result<()> {
        segment.writer.get_ref().sync_all()?;
        #[cfg(test)]
        self.row_syncs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Record a successful append's last sequence for its segment. A segment
    /// whose entry a failed append removed stays unrecorded, and so is always
    /// parsed, until open or retraction rebuilds the map: it may still hold
    /// rows above any sequence a later append reuses.
    fn record_segment_maximum(&self, segment: &ActiveSegment, size_before: u64, last_seq: u64) {
        let mut maxima = self.segment_maxima.lock().unwrap();
        if size_before == 0 || maxima.contains_key(&segment.id) {
            maxima.insert(segment.id, last_seq);
        }
    }

    fn finish_failed_append<T>(
        &self,
        segment: &mut ActiveSegment,
        recovery: Option<TasklessAppendIntent>,
        append_error: crate::error::FlapjackError,
    ) -> crate::error::Result<T> {
        // Rows may have reached this segment without its maximum learning of
        // them, and later appends reuse their sequences. Forget the maximum so
        // readers parse the segment instead of skipping it, until reopen or
        // retraction rebuilds it from disk (see record_segment_maximum).
        self.segment_maxima.lock().unwrap().remove(&segment.id);
        // Keep the existing taskless rollback owner while the pipeline is off.
        // Even a successful rollback cannot let an HA worker append past an
        // uncertain failure without reopening and proving the durable suffix.
        let result = self.finish_failed_append_inner(segment, recovery, append_error);
        #[cfg(feature = "s3-snapshots")]
        if self.ha_append_checks_enabled() {
            if let Err(error) = &result {
                segment.recovery_failure = Some(error.to_string());
                self.recovery_required.store(true, Ordering::Release);
            }
        }
        result
    }

    fn finish_failed_append_inner<T>(
        &self,
        segment: &mut ActiveSegment,
        recovery: Option<TasklessAppendIntent>,
        append_error: crate::error::FlapjackError,
    ) -> crate::error::Result<T> {
        let Some(intent) = recovery else {
            return Err(append_error);
        };
        let intent = match self.renew_taskless_intent_before_rollback(&intent) {
            Ok(intent) => intent,
            Err(evidence_error) => {
                let failure = format!(
                    "taskless oplog append failed ({append_error}); failed to preserve unresolved recovery evidence ({evidence_error})"
                );
                segment.recovery_failure = Some(failure.clone());
                return Err(crate::error::FlapjackError::Io(failure));
            }
        };
        #[cfg(any(test, feature = "fault-injection"))]
        let rollback_result = crate::index::write_queue::inject_finalization_fault(
            &self.tenant_id,
            crate::index::write_queue::FinalizationFaultPoint::DuringTasklessOplogRollback,
        )
        .and_then(|()| self.rollback_taskless_append(segment, &intent));
        #[cfg(not(any(test, feature = "fault-injection")))]
        let rollback_result = self.rollback_taskless_append(segment, &intent);
        if let Err(rollback_error) = rollback_result {
            let failure = format!(
                "taskless oplog append failed ({append_error}); durable rollback failed ({rollback_error})"
            );
            segment.recovery_failure = Some(failure.clone());
            return Err(crate::error::FlapjackError::Io(failure));
        }
        Err(append_error)
    }

    fn renew_taskless_intent_before_rollback(
        &self,
        intent: &TasklessAppendIntent,
    ) -> crate::error::Result<TasklessAppendIntent> {
        let mut renewed_intent = intent.clone();
        renewed_intent.generation = intent.generation.checked_add(1).ok_or_else(|| {
            crate::error::FlapjackError::Io(
                "taskless append recovery generation is exhausted".into(),
            )
        })?;
        write_recovery_json(&self.dir.join(TASKLESS_APPEND_INTENT_FILE), &renewed_intent)?;
        Ok(renewed_intent)
    }

    fn rollback_taskless_append(
        &self,
        segment: &mut ActiveSegment,
        intent: &TasklessAppendIntent,
    ) -> crate::error::Result<()> {
        let retention_floor = Self::restore_taskless_append_boundary(&self.dir, intent)?;
        self.reopen_active_segment_after_retraction(segment, retention_floor)?;
        self.current_seq.store(intent.prior_seq, Ordering::SeqCst);
        Ok(())
    }

    /// TODO: Document OpLog.committed_task_ids.
    pub(crate) fn committed_task_ids(
        &self,
        committed_seq: u64,
    ) -> crate::error::Result<BTreeSet<String>> {
        let mut segment = self.segment.lock().unwrap();
        segment.writer.flush()?;
        let mut ids = BTreeSet::new();
        for entry in sorted_segment_entries(&self.dir)? {
            #[cfg(test)]
            self.read_segments.fetch_add(1, Ordering::Relaxed);
            for line in BufReader::new(File::open(entry.path())?).lines() {
                if let Ok(entry) = serde_json::from_str::<OpLogEntry>(&line?) {
                    if entry.seq <= committed_seq {
                        if let Some(id) = payload_task_id(&entry.payload) {
                            ids.insert(id.to_owned());
                        }
                    }
                }
            }
        }
        Ok(ids)
    }

    /// Physically retract every durable entry with `seq >= from_seq`, removing
    /// the suffix from the segment files so a subsequent restart never replays
    /// it. This is the retraction primitive that closes DUR-1: when a batch's
    /// Tantivy commit fails, the oplog rows appended for that batch must be
    /// erased, not merely left un-acknowledged, or recovery would resurrect
    /// writes the client was told failed.
    ///
    /// Retraction keys on the sequence floor rather than on returned receipts,
    /// so a partially written batch whose receipts never reached the caller is
    /// also erased. Returns the number of entries removed and fails closed on
    /// any I/O error, leaving the caller to treat the batch as non-terminal.
    pub fn retract_from(&self, from_seq: u64) -> crate::error::Result<u64> {
        let mut segment = self.segment.lock().unwrap();
        let retention_floor = read_retention_floor(&self.dir)?;
        segment.writer.flush().map_err(|error| {
            oplog_io_error(
                "flush active oplog segment before retraction",
                &segment.path,
                error,
            )
        })?;

        let outcome = retract_suffix_segments(&self.dir, &segment.path, from_seq)?;
        if outcome.changed {
            self.reopen_active_segment_after_retraction(&mut segment, retention_floor)?;
        }
        Ok(outcome.removed)
    }

    /// Retract only task-tagged entries for a failed write-queue batch, leaving
    /// unrelated synchronous metadata rows in the same sequence suffix intact.
    pub fn retract_tasks_from<'a, I>(&self, from_seq: u64, task_ids: I) -> crate::error::Result<u64>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let task_ids: BTreeSet<String> = task_ids.into_iter().map(str::to_string).collect();
        if task_ids.is_empty() {
            return Ok(0);
        }

        let mut segment = self.segment.lock().unwrap();
        let retention_floor = read_retention_floor(&self.dir)?;
        segment.writer.flush().map_err(|error| {
            oplog_io_error(
                "flush active oplog segment before task retraction",
                &segment.path,
                error,
            )
        })?;

        let outcome = retract_task_segments(&self.dir, &segment.path, from_seq, &task_ids)?;
        if outcome.changed {
            self.reopen_active_segment_after_retraction(&mut segment, retention_floor)?;
        }
        Ok(outcome.removed)
    }

    fn reopen_active_segment_after_retraction(
        &self,
        segment: &mut ActiveSegment,
        retention_floor: u64,
    ) -> crate::error::Result<()> {
        let (scanned_max_seq, max_segment_id, bounds) = Self::scan_existing(&self.dir)?;
        // The verified retention floor remains authoritative after the last
        // uncommitted rows are compensated, just as when opening the log.
        let max_seq = scanned_max_seq.max(retention_floor);
        let active_segment_id = max_segment_id.max(1);
        let active_segment_path = self
            .dir
            .join(format!("segment_{active_segment_id:04}.jsonl"));
        let active_segment_size = active_segment_path
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let segment_existed = active_segment_path.exists();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_segment_path)?;
        if !segment_existed {
            file.sync_all()?;
            crate::index::utils::sync_parent_directory(&active_segment_path)?;
        }
        *segment = ActiveSegment {
            writer: BufWriter::new(file),
            path: active_segment_path,
            size: active_segment_size,
            id: active_segment_id,
            recovery_failure: None,
        };
        self.current_seq.store(max_seq, Ordering::SeqCst);
        *self.segment_maxima.lock().unwrap() = bounds;
        *self.bounded_position.lock().unwrap() = None;
        Ok(())
    }

    fn rotate_segment_locked(&self, seg: &mut ActiveSegment) -> crate::error::Result<()> {
        seg.writer.flush()?;
        let new_id = seg.id + 1;
        let new_path = self.dir.join(format!("segment_{new_id:04}.jsonl"));
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&new_path)?;
        file.sync_all()?;
        crate::index::utils::sync_parent_directory(&new_path)?;
        seg.writer = BufWriter::new(file);
        seg.path = new_path;
        seg.size = 0;
        seg.id = new_id;
        Ok(())
    }

    #[cfg(any(test, feature = "fault-injection", feature = "test-support"))]
    pub(crate) fn rotate_segment_for_test(&self) -> crate::error::Result<()> {
        let mut seg = self.segment.lock().unwrap();
        self.rotate_segment_locked(&mut seg)
    }

    #[cfg(test)]
    pub(crate) fn set_segment_max_bytes_for_test(&self, segment_max_bytes: u64) {
        self.segment_max_bytes
            .store(segment_max_bytes, Ordering::Relaxed);
    }

    /// One bound for uploader work detection and reads. The opt-in pipeline
    /// uploads only through NUMBERING's fsynced ceiling, independently of APPLY.
    /// Other paths retain the committed watermark and its publication fence.
    pub(crate) fn committed_read_ceiling(&self) -> crate::error::Result<u64> {
        #[cfg(feature = "s3-snapshots")]
        if self.ha_pipeline_context().is_some() {
            return Ok(self.ha_upload_ceiling().min(self.current_seq()));
        }
        let committed = self.committed_seq()?.unwrap_or(0).min(self.current_seq());
        #[cfg(feature = "s3-snapshots")]
        let committed = if self.ha_append_checks_enabled() {
            committed.min(self.ha_upload_ceiling())
        } else {
            committed
        };
        Ok(committed)
    }

    /// HA-only bounded upload suffix, using the pipeline's numbered ceiling
    /// or the committed bound above. Older segments are skipped by their
    /// actual maximum sequence, not their filename. The cursor also remembers
    /// a byte offset for successive reads of the active segment. At most one
    /// oversized row is admitted; no backlog-sized allocation is made.
    pub(crate) fn read_committed_bounded(
        &self,
        since: u64,
        max_bytes: usize,
    ) -> crate::error::Result<Vec<OpLogEntry>> {
        self.read_bounded(since, max_bytes, true)
    }

    /// Recovery holds the oplog recovery permit and reads only its uncommitted
    /// suffix, with the same size/segment bounds as the uploader.
    #[cfg(any(feature = "s3-snapshots", test))]
    pub(crate) fn read_recovery_bounded(
        &self,
        since: u64,
        max_bytes: usize,
    ) -> crate::error::Result<Vec<OpLogEntry>> {
        self.read_bounded(since, max_bytes, false)
    }

    fn read_bounded(
        &self,
        since: u64,
        max_bytes: usize,
        committed_only: bool,
    ) -> crate::error::Result<Vec<OpLogEntry>> {
        let waiting = tracing::enabled!(target: "flapjack_write_timing", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        let mut segment = self.segment.lock().unwrap();
        let acquired = waiting.map(|_| std::time::Instant::now());
        let result = self.read_bounded_locked(&mut segment, since, max_bytes, committed_only);
        drop(segment);
        if let (Some(waiting), Some(acquired)) = (waiting, acquired) {
            let released = std::time::Instant::now();
            // Emit only after unlocking: log-sink contention must neither extend
            // the segment critical section nor escape its measured hold interval.
            crate::index::write_queue::trace_write_phase(
                "oplog_read_segment_wait",
                acquired.duration_since(waiting),
                &[],
            );
            crate::index::write_queue::trace_write_phase(
                "oplog_read_segment_hold",
                released.duration_since(acquired),
                &[],
            );
        }
        result
    }

    fn read_bounded_locked(
        &self,
        segment: &mut ActiveSegment,
        since: u64,
        max_bytes: usize,
        committed_only: bool,
    ) -> crate::error::Result<Vec<OpLogEntry>> {
        segment.writer.flush()?;
        let committed = if committed_only {
            self.committed_read_ceiling()?
        } else {
            self.current_seq()
        };
        if committed < since {
            return Err(crate::error::FlapjackError::Io(
                "HA committed prefix moved backwards".into(),
            ));
        }
        if committed == since {
            return Ok(Vec::new());
        }
        let bounds = self.segment_maxima.lock().unwrap();
        let cached = *self.bounded_position.lock().unwrap();
        let mut result = Vec::new();
        let mut size = 2; // JSON array brackets, plus commas below.
        let mut through = since;
        for entry in sorted_segment_entries(&self.dir)? {
            let id = segment_id_from_path(&entry.path()).unwrap();
            if bounds.get(&id).is_some_and(|maximum| *maximum <= since) {
                continue;
            }
            #[cfg(test)]
            self.read_segments.fetch_add(1, Ordering::Relaxed);
            let mut file = File::open(entry.path())?;
            if let Some((seq, cached_id, offset)) = cached {
                if seq == since && cached_id == id {
                    file.seek(SeekFrom::Start(offset))?;
                }
            }
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    break;
                }
                if line.trim().is_empty() {
                    continue;
                }
                let row: OpLogEntry = serde_json::from_str(&line)?;
                if row.seq <= since {
                    continue;
                }
                if row.seq > committed {
                    break;
                }
                if through.checked_add(1) != Some(row.seq) {
                    return Err(crate::error::FlapjackError::Io(
                        "HA oplog sequence gap".into(),
                    ));
                }
                let row_size = serde_json::to_vec(&row)?.len() + usize::from(!result.is_empty());
                if !result.is_empty() && size + row_size > max_bytes {
                    return Ok(result);
                }
                size += row_size;
                through = row.seq;
                *self.bounded_position.lock().unwrap() =
                    Some((through, id, reader.stream_position()?));
                result.push(row);
                if size >= max_bytes || through == committed {
                    return Ok(result);
                }
            }
        }
        if through != committed {
            return Err(crate::error::FlapjackError::Io(
                "HA committed rows missing".into(),
            ));
        }
        Ok(result)
    }

    /// Drop one cached segment maximum, as if it had never been recorded.
    #[cfg(test)]
    pub(crate) fn forget_segment_maximum_for_test(&self, segment_id: u32) {
        self.segment_maxima.lock().unwrap().remove(&segment_id);
    }

    #[cfg(test)]
    pub(crate) fn take_read_segments(&self) -> u64 {
        self.read_segments.swap(0, Ordering::Relaxed)
    }

    /// First retained coordinate without materializing the retained prefix.
    pub(crate) fn first_replacement_sequence(&self) -> crate::error::Result<Option<u64>> {
        let mut segment = self.segment.lock().unwrap();
        segment.writer.flush()?;
        for entry in sorted_segment_entries(&self.dir)? {
            for line in BufReader::new(File::open(entry.path())?).lines() {
                let line = line?;
                if !line.trim().is_empty() {
                    return Ok(Some(serde_json::from_str::<OpLogEntry>(&line)?.seq));
                }
            }
        }
        Ok(None)
    }

    /// Copy certified canonical rows into an unpublished replacement prefix.
    /// This is not public admission: on any error its caller aborts the owned
    /// private generation. Row contents and sequence coordinates are unchanged.
    pub(crate) fn append_replacement_prefix(
        &self,
        rows: &[OpLogEntry],
    ) -> crate::error::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut segment = self.segment.lock().unwrap();
        let before = self.current_seq();
        for (offset, row) in rows.iter().enumerate() {
            if row.tenant_id != self.tenant_id || row.seq != before + offset as u64 + 1 {
                return Err(crate::error::FlapjackError::ReplacementHistoryUnavailable);
            }
        }
        let size_before = segment.size;
        for row in rows {
            let encoded = serde_json::to_vec(row)?;
            segment.writer.write_all(&encoded)?;
            segment.writer.write_all(b"\n")?;
            segment.size += encoded.len() as u64 + 1;
        }
        segment.writer.flush()?;
        segment.writer.get_ref().sync_all()?;
        let last = rows.last().unwrap().seq;
        self.record_segment_maximum(&segment, size_before, last);
        self.current_seq.store(last, Ordering::SeqCst);
        if segment.size >= self.segment_max_bytes.load(Ordering::Relaxed) {
            self.rotate_segment_locked(&mut segment)?;
        }
        Ok(())
    }

    /// Read all entries with a sequence number strictly greater than `since_seq`.
    ///
    /// Flushes the active writer before reading, scans every segment file in order, and returns results sorted by sequence number.
    pub fn read_since(&self, since_seq: u64) -> crate::error::Result<Vec<OpLogEntry>> {
        let mut segment = self.segment.lock().unwrap();
        segment.writer.flush()?;
        self.scan_entries_locked(since_seq, MalformedRowPolicy::Skip)
    }

    /// Read the one retained row with `sequence`, for an append receipt.
    ///
    /// Sealed segments whose recorded maximum is below `sequence` cannot hold
    /// the row and are skipped, so the cost no longer grows with the retained
    /// log. A successful append records its segment's maximum after its rows
    /// are written; open and retraction rebuild the map from disk; HA trim
    /// removes the entries of deleted segments; a failed append removes its
    /// segment's entry, which stays absent until the next rebuild. A segment
    /// without a recorded maximum is parsed. Malformed rows are skipped as in
    /// `read_since`, so a corrupt row reads as absent.
    pub(crate) fn read_retained_row(
        &self,
        sequence: u64,
    ) -> crate::error::Result<Option<OpLogEntry>> {
        let mut segment = self.segment.lock().unwrap();
        segment.writer.flush()?;
        let maxima = self.segment_maxima.lock().unwrap().clone();
        for entry in sorted_segment_entries(&self.dir)? {
            let below = segment_id_from_path(&entry.path())
                .and_then(|id| maxima.get(&id))
                .is_some_and(|maximum| *maximum < sequence);
            if below {
                continue;
            }
            #[cfg(test)]
            self.read_segments.fetch_add(1, Ordering::Relaxed);
            for line in BufReader::new(File::open(entry.path())?).lines() {
                if let Ok(row) = serde_json::from_str::<OpLogEntry>(&line?) {
                    if row.seq == sequence {
                        return Ok(Some(row));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Capture and materialize one immutable committed prefix while segment
    /// replacement and retention are excluded by the segment lock.
    pub fn read_committed_since(
        &self,
        since_seq: u64,
    ) -> crate::error::Result<CommittedOpLogSnapshot> {
        let mut segment = self.segment.lock().unwrap();
        segment.writer.flush()?;
        let current_seq = self.committed_seq()?.unwrap_or(0).min(self.current_seq());
        #[cfg(test)]
        if let Some(hook) = COMMITTED_SNAPSHOT_AFTER_BOUND_HOOKS.get(&self.tenant_id) {
            let hook = std::sync::Arc::clone(hook.value());
            hook();
        }
        let retained = self.scan_entries_locked(0, MalformedRowPolicy::Reject)?;
        let oldest_retained_seq = match retained.first() {
            Some(entry) => Some(entry.seq),
            None if current_seq == 0 => None,
            // A fully retired committed prefix has no physical first row. Expose
            // the next available coordinate so catch-up consumers still detect
            // every request below the retention floor as a gap.
            None => Some(current_seq.checked_add(1).ok_or_else(|| {
                crate::error::FlapjackError::Io(
                    "oplog sequence space is exhausted after full retention".to_string(),
                )
            })?),
        };
        let ops = retained
            .into_iter()
            .filter(|entry| entry.seq > since_seq && entry.seq <= current_seq)
            .collect();
        Ok(CommittedOpLogSnapshot {
            ops,
            current_seq,
            oldest_retained_seq,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_committed_snapshot_after_bound_hook_for_test(
        &self,
        hook: CommittedSnapshotHook,
    ) -> CommittedSnapshotHookGuard {
        COMMITTED_SNAPSHOT_AFTER_BOUND_HOOKS.insert(self.tenant_id.clone(), hook);
        CommittedSnapshotHookGuard {
            tenant_id: self.tenant_id.clone(),
        }
    }

    fn scan_entries_locked(
        &self,
        since_seq: u64,
        malformed_rows: MalformedRowPolicy,
    ) -> crate::error::Result<Vec<OpLogEntry>> {
        let mut results = Vec::new();
        for entry in sorted_segment_entries(&self.dir)? {
            #[cfg(test)]
            self.read_segments.fetch_add(1, Ordering::Relaxed);
            let reader = BufReader::new(File::open(entry.path())?);
            for line in reader.lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let op = match serde_json::from_str::<OpLogEntry>(&line) {
                    Ok(op) => op,
                    Err(_) if malformed_rows == MalformedRowPolicy::Skip => continue,
                    Err(error) => return Err(error.into()),
                };
                if op.seq > since_seq {
                    results.push(op);
                }
            }
        }
        results.sort_by_key(|entry| entry.seq);
        Ok(results)
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn set_ha_trim_limit(&self, through: u64) {
        self.ha_trim_limit.fetch_max(through, Ordering::AcqRel);
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn ha_trim_limit(&self) -> u64 {
        self.ha_trim_limit.load(Ordering::Acquire)
    }

    /// Remove old segment files whose entries all have sequence numbers below `before_seq`.
    ///
    /// Skips the currently active segment. Only deletes a file when every entry in it has a sequence number less than `before_seq`.
    ///
    /// # Returns
    ///
    /// The number of segment files removed.
    pub fn truncate_before(&self, before_seq: u64) -> crate::error::Result<u64> {
        #[cfg(feature = "s3-snapshots")]
        let _copy_guard = self
            .ha_copy_gate
            .as_ref()
            .map(|gate| gate.lock().unwrap_or_else(|poison| poison.into_inner()));
        let mut seg = self.segment.lock().unwrap();
        seg.writer.flush()?;
        let current_seg_name = seg.path.file_name().unwrap().to_str().unwrap().to_string();

        let entries = sorted_segment_entries(&self.dir)?;
        let mut removable = Vec::new();
        // Sealed segments are immutable. Reuse the maintained sequence bounds
        // for HA so a snapshot trim never scans gigabytes under the writer lock.
        let cached_bounds = cfg!(feature = "s3-snapshots")
            && std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1");

        for entry in entries {
            let name = entry.file_name().to_str().unwrap().to_string();
            if name == current_seg_name {
                continue;
            }
            let id = segment_id_from_path(&entry.path()).unwrap();
            let cached = cached_bounds
                .then(|| self.segment_maxima.lock().unwrap().get(&id).copied())
                .flatten();
            let max_seq_in_file = match cached {
                Some(maximum) => maximum,
                None => {
                    let reader = BufReader::new(File::open(entry.path())?);
                    let mut maximum = 0u64;
                    for line in reader.lines() {
                        if let Ok(op) = serde_json::from_str::<OpLogEntry>(&line?) {
                            maximum = maximum.max(op.seq);
                        }
                    }
                    maximum
                }
            };
            if max_seq_in_file > 0 && max_seq_in_file < before_seq {
                removable.push((entry.path(), max_seq_in_file));
            }
        }

        let Some(retained_through) = removable.iter().map(|(_, max_seq)| *max_seq).max() else {
            return Ok(0);
        };
        let retained_through = retained_through.max(read_retention_floor(&self.dir)?);
        write_recovery_json(
            &self.dir.join(RETENTION_FLOOR_FILE),
            &RetentionFloor {
                version: RETENTION_FLOOR_VERSION,
                retained_through,
            },
        )?;
        for (path, _) in &removable {
            remove_segment_file(path)?;
            if cached_bounds {
                if let Some(id) = segment_id_from_path(path) {
                    self.segment_maxima.lock().unwrap().remove(&id);
                }
            }
        }
        if cached_bounds {
            *self.bounded_position.lock().unwrap() = None;
        }

        Ok(removable.len() as u64)
    }
}

pub(crate) fn payload_object_id(payload: &serde_json::Value) -> Option<std::borrow::Cow<'_, str>> {
    payload
        .get("objectID")
        .and_then(|value| value.as_str())
        .map(Into::into)
        .or_else(|| {
            let body = payload.get("body")?.as_object()?;
            crate::types::Document::json_identity(body)
                .ok()
                .map(|(id, _)| id)
        })
        .filter(|object_id| !object_id.is_empty())
}

pub(crate) fn payload_task_id(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get(OPLOG_TASK_ID_FIELD)
        .and_then(|value| value.as_str())
}

#[path = "oplog_retraction.rs"]
mod oplog_retraction;
use oplog_retraction::*;

#[cfg(test)]
static SCAN_ROWS: once_cell::sync::Lazy<dashmap::DashMap<PathBuf, u64>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);
#[cfg(test)]
pub(crate) fn take_scan_rows_for_test(path: &Path) -> u64 {
    SCAN_ROWS.remove(path).map(|(_, count)| count).unwrap_or(0)
}

#[cfg(test)]
thread_local! { static BOUND_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn sorted_segment_entries(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let mut entries: Vec<_> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .map(|_| segment_id_from_path(&entry.path()).is_some())
                .unwrap_or(false)
        })
        .collect();
    // The four-digit filename width is a minimum; segment IDs keep growing.
    entries.sort_by_key(|entry| segment_id_from_path(&entry.path()).unwrap());
    Ok(entries)
}

fn segment_id_from_path(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("segment_")?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn revision_bounded_recovery_keeps_uncommitted_suffix() {
        let root = tempfile::tempdir().unwrap();
        let log = super::OpLog::open(&root.path().join("oplog"), "docs", "writer").unwrap();
        log.append_batch(&[
            ("delete".into(), serde_json::json!({"objectID":"one"})),
            ("delete".into(), serde_json::json!({"objectID":"two"})),
        ])
        .unwrap();
        super::write_committed_seq(root.path(), 1).unwrap();
        assert!(log.read_committed_bounded(1, 1024).unwrap().is_empty());
        let suffix = log.read_recovery_bounded(1, 1024).unwrap();
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].seq, 2);
    }

    #[test]
    fn revision_oplog_open_does_not_parse_history_twice() {
        let root = tempfile::tempdir().unwrap();
        let log = super::OpLog::open(root.path(), "docs", "writer").unwrap();
        let rows: Vec<_> = (0..250)
            .map(|n| {
                (
                    "delete".into(),
                    serde_json::json!({"objectID":n.to_string()}),
                )
            })
            .collect();
        log.append_batch(&rows).unwrap();
        log.rotate_segment_for_test().unwrap();
        log.append_batch(&rows).unwrap();
        drop(log);
        super::take_scan_rows_for_test(root.path());
        super::BOUND_SCANS.with(|count| count.set(0));
        let _log = super::OpLog::open(root.path(), "docs", "writer").unwrap();
        assert_eq!(super::BOUND_SCANS.with(|count| count.get()), 1);
        assert_eq!(super::take_scan_rows_for_test(root.path()), 500);
    }

    #[test]
    fn revision_oplog_ignores_non_numeric_segment() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("segment_stray.jsonl"), b"stray").unwrap();
        let log = super::OpLog::open(root.path(), "docs", "writer").unwrap();
        assert_eq!(log.current_seq(), 0);
    }
    include!("oplog_tests.rs");
}

#[cfg(test)]
#[path = "oplog_receipt_tests.rs"]
mod receipt_tests;

#[cfg(test)]
#[path = "oplog_trim_tests.rs"]
mod trim_tests;
