use super::fsops::{
    fsync_dir, fsync_file, reject_symlinked_managed_path_components, rename_with_transient_retry,
};
use super::{PublicationPaths, PublicationTarget};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Condvar, Mutex, OnceLock};

const PUBLICATION_DIR: &str = ".publication";
const EPOCH_FILE: &str = "epoch";
const EPOCH_TEMP_FILE: &str = "epoch.tmp";
const EPOCH_LOCK_FILE: &str = "epoch.lock";
const MAX_CANONICAL_EPOCH_BYTES: u64 = u64::MAX.ilog10() as u64 + 1;

// `Serialize`/`Deserialize` let the publication journal reuse this epoch owner as
// `E_old`/`E_new` fence evidence; the durable epoch file itself stays plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationEpoch(pub u64);

#[derive(Debug)]
pub enum PublicationEpochError {
    CorruptState {
        path: PathBuf,
    },
    ExpectedMismatch {
        expected: PublicationEpoch,
        actual: PublicationEpoch,
    },
    Overflow {
        current: PublicationEpoch,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Debug)]
pub enum PublicationEpochAdmissionError {
    Busy,
    Stale {
        observed: PublicationEpoch,
        current: PublicationEpoch,
    },
    Epoch(PublicationEpochError),
}

#[derive(Debug)]
pub struct PublicationEpochFence {
    _lock: File,
    _pending_advance: PublicationEpochPendingAdvance,
    previous: PublicationEpoch,
    advanced: PublicationEpoch,
}

/// Exclusive admission fence over a publication target that does **not** advance
/// the durable epoch.
///
/// Tenant quiesce needs the same admission stop a publication advance gets — every
/// concurrent [`try_validate_publication_epoch_admission`] must fail fast with
/// `Busy` — but a quiesce publishes no new generation, so bumping the durable epoch
/// would record a publication that never happened. Both fences rest on the same two
/// owners: the in-process pending-advance registry (fast-fail for admission) and the
/// exclusive `epoch.lock` file lock (cross-process exclusion).
#[derive(Debug)]
pub struct PublicationAdmissionFence {
    _lock: File,
    _pending_advance: PublicationEpochPendingAdvance,
}

#[derive(Debug)]
pub struct PublicationEpochAdmissionGuard {
    _lock: File,
    observed: PublicationEpoch,
}

#[derive(Debug)]
struct PublicationEpochPendingAdvance {
    lock_path: PathBuf,
}

#[derive(Debug, Default)]
struct PublicationAdmissionRegistry {
    pending_advances: BTreeMap<PathBuf, usize>,
    unfenced_operations: BTreeMap<PathBuf, usize>,
}

#[derive(Debug)]
pub(crate) struct PublicationUnfencedOperation {
    lock_path: PathBuf,
}

static PUBLICATION_ADMISSION_REGISTRY: OnceLock<(Mutex<PublicationAdmissionRegistry>, Condvar)> =
    OnceLock::new();

#[cfg(test)]
type PublicationEpochAdvanceCheckpointHook =
    Arc<dyn Fn(&PublicationTarget, PublicationEpoch) + Send + Sync + 'static>;

#[cfg(test)]
type PublicationEpochAdmissionLockCheckpointHook = Arc<dyn Fn(&Path) + Send + Sync + 'static>;

#[cfg(test)]
type PublicationEpochAdmissionPreLockCheckpointHook = Arc<dyn Fn(&Path) + Send + Sync + 'static>;

#[cfg(test)]
type PublicationEpochOpenLockFileCheckpointHook = Arc<dyn Fn(&Path) + Send + Sync + 'static>;

#[cfg(test)]
static PUBLICATION_EPOCH_ADVANCE_CHECKPOINT_HOOK: OnceLock<
    Mutex<Option<PublicationEpochAdvanceCheckpointHook>>,
> = OnceLock::new();

#[cfg(test)]
static PUBLICATION_EPOCH_ADMISSION_LOCK_CHECKPOINT_HOOK: OnceLock<
    Mutex<Option<PublicationEpochAdmissionLockCheckpointHook>>,
> = OnceLock::new();

#[cfg(test)]
static PUBLICATION_EPOCH_ADMISSION_PRE_LOCK_CHECKPOINT_HOOK: OnceLock<
    Mutex<Option<PublicationEpochAdmissionPreLockCheckpointHook>>,
> = OnceLock::new();

#[cfg(test)]
static PUBLICATION_EPOCH_OPEN_LOCK_FILE_CHECKPOINT_HOOK: OnceLock<
    Mutex<Option<PublicationEpochOpenLockFileCheckpointHook>>,
> = OnceLock::new();

#[cfg(test)]
pub(crate) struct PublicationEpochAdvanceCheckpointHookGuard {
    previous: Option<PublicationEpochAdvanceCheckpointHook>,
}

#[cfg(test)]
pub(crate) struct PublicationEpochAdmissionLockCheckpointHookGuard {
    previous: Option<PublicationEpochAdmissionLockCheckpointHook>,
}

#[cfg(test)]
pub(crate) struct PublicationEpochAdmissionPreLockCheckpointHookGuard {
    previous: Option<PublicationEpochAdmissionPreLockCheckpointHook>,
}

#[cfg(test)]
pub(crate) struct PublicationEpochOpenLockFileCheckpointHookGuard {
    previous: Option<PublicationEpochOpenLockFileCheckpointHook>,
}

#[cfg(test)]
impl Drop for PublicationEpochAdvanceCheckpointHookGuard {
    fn drop(&mut self) {
        *publication_epoch_advance_checkpoint_hook().lock().unwrap() = self.previous.take();
    }
}

#[cfg(test)]
impl Drop for PublicationEpochAdmissionLockCheckpointHookGuard {
    fn drop(&mut self) {
        *publication_epoch_admission_lock_checkpoint_hook()
            .lock()
            .unwrap() = self.previous.take();
    }
}

#[cfg(test)]
impl Drop for PublicationEpochAdmissionPreLockCheckpointHookGuard {
    fn drop(&mut self) {
        *publication_epoch_admission_pre_lock_checkpoint_hook()
            .lock()
            .unwrap() = self.previous.take();
    }
}

#[cfg(test)]
impl Drop for PublicationEpochOpenLockFileCheckpointHookGuard {
    fn drop(&mut self) {
        *publication_epoch_open_lock_file_checkpoint_hook()
            .lock()
            .unwrap() = self.previous.take();
    }
}

impl PublicationEpochAdmissionGuard {
    pub fn observed(&self) -> PublicationEpoch {
        self.observed
    }
}

impl PublicationEpochFence {
    pub fn previous(&self) -> PublicationEpoch {
        self.previous
    }

    pub fn advanced(&self) -> PublicationEpoch {
        self.advanced
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationEpochPaths {
    pub epoch: PathBuf,
    pub temp: PathBuf,
    pub lock: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublicationEpochObservation {
    AbsentInitial,
    AbsentWithSidecars,
    Durable(PublicationEpoch),
}

impl PublicationEpochObservation {
    pub(super) fn value(self) -> PublicationEpoch {
        match self {
            Self::AbsentInitial | Self::AbsentWithSidecars => PublicationEpoch(0),
            Self::Durable(epoch) => epoch,
        }
    }

    pub(super) fn durable_epoch(self) -> Option<PublicationEpoch> {
        match self {
            Self::AbsentInitial | Self::AbsentWithSidecars => None,
            Self::Durable(epoch) => Some(epoch),
        }
    }

    pub(super) fn has_sidecar_residue(self) -> bool {
        matches!(self, Self::AbsentWithSidecars)
    }
}

pub fn publication_epoch_paths_for_target_path(target_path: &Path) -> PublicationEpochPaths {
    let base = target_path.parent().unwrap_or_else(|| Path::new(""));
    let target_name = target_path
        .file_name()
        .expect("publication target path includes validated target name");
    let namespace = base.join(PUBLICATION_DIR).join(target_name);
    PublicationEpochPaths {
        epoch: namespace.join(EPOCH_FILE),
        temp: namespace.join(EPOCH_TEMP_FILE),
        lock: namespace.join(EPOCH_LOCK_FILE),
    }
}

pub fn read_publication_epoch(
    base: &Path,
    target: &PublicationTarget,
) -> Result<PublicationEpoch, PublicationEpochError> {
    observe_publication_epoch(base, target).map(PublicationEpochObservation::value)
}

/// Establish durable epoch zero only for a newly owned, still-vacant namespace.
/// Unknown preexisting residue is never reconstructed as an initial epoch.
pub(super) fn initialize_vacant_target_epoch(
    base: &Path,
    target: &PublicationTarget,
) -> Result<(), PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    let live = base.join(target.as_str());
    let root = base.join(PUBLICATION_DIR);
    let namespace = root.join(target.as_str());
    let at = |path: &Path, source| PublicationEpochError::Io {
        path: path.to_path_buf(),
        source,
    };
    reject_epoch_managed_paths(base, &paths, &paths.lock)?;
    reject_symlinked_managed_path_components(base, &live, "publication target")
        .map_err(|error| at(&live, error))?;
    match fs::symlink_metadata(&live) {
        // A concurrent creator won. Its existing target is quiesced by the
        // snapshot owner later; do not mint a vacancy certificate for it.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(at(&live, error)),
    }
    let sync_namespace = || sync_epoch_namespace(base, &paths);
    let require_durable_epoch = || match observe_publication_epoch(base, target)? {
        PublicationEpochObservation::Durable(_) => sync_namespace(),
        _ => Err(PublicationEpochError::CorruptState {
            path: namespace.clone(),
        }),
    };
    match fs::symlink_metadata(&namespace) {
        // Also avoids taking a second lock when a quiesced, explicitly deleted
        // destination already has durable epoch evidence.
        Ok(_) => return require_durable_epoch(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(at(&namespace, error)),
    }

    let pending = PublicationEpochPendingAdvance::register(paths.lock.clone());
    wait_for_unfenced_publication_operations(&paths.lock);
    fs::create_dir_all(&root).map_err(|error| at(&root, error))?;
    match fs::create_dir(&namespace) {
        Ok(()) => {}
        // The pre-lock absence observation is not authority: only the atomic
        // directory creator may establish zero. A racing initializer may need
        // one retry; an unknown namespace stays refused.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return require_durable_epoch()
        }
        Err(error) => return Err(at(&namespace, error)),
    }
    let _fence = PublicationAdmissionFence {
        _lock: acquire_epoch_lock(base, &paths)?,
        _pending_advance: pending,
    };
    initialize_locked_vacant_target_epoch(base, target, &paths)
}

// The caller holds the exclusive lock. Only an absent target with no metadata
// beyond its regular lock file may be established as vacant epoch zero.
fn initialize_locked_vacant_target_epoch(
    base: &Path,
    target: &PublicationTarget,
    paths: &PublicationEpochPaths,
) -> Result<(), PublicationEpochError> {
    let live = base.join(target.as_str());
    let namespace = paths.lock.parent().expect("target lock has a namespace");
    let at = |path: &Path, source| PublicationEpochError::Io {
        path: path.to_path_buf(),
        source,
    };
    reject_symlinked_managed_path_components(base, &live, "publication target")
        .map_err(|error| at(&live, error))?;
    match fs::symlink_metadata(&live) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(at(&live, error)),
    }
    for entry in fs::read_dir(namespace).map_err(|error| at(namespace, error))? {
        let entry = entry.map_err(|error| at(namespace, error))?;
        if entry.path() != paths.lock
            || !entry
                .file_type()
                .map_err(|error| at(&entry.path(), error))?
                .is_file()
        {
            return Err(PublicationEpochError::CorruptState { path: entry.path() });
        }
    }
    persist_epoch(base, paths, PublicationEpoch(0))?;
    sync_epoch_namespace(base, paths)
}

fn sync_epoch_namespace(
    base: &Path,
    paths: &PublicationEpochPaths,
) -> Result<(), PublicationEpochError> {
    let namespace = paths.lock.parent().expect("target lock has a namespace");
    let root = base.join(PUBLICATION_DIR);
    for directory in [namespace, root.as_path(), base] {
        fsync_dir(directory).map_err(|source| PublicationEpochError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

pub(crate) fn capture_publication_epoch(
    base: &Path,
    target: &PublicationTarget,
) -> Result<PublicationEpoch, PublicationEpochAdmissionError> {
    read_publication_epoch(base, target).map_err(PublicationEpochAdmissionError::Epoch)
}

pub(crate) fn try_validate_publication_epoch_admission(
    base: &Path,
    target: &PublicationTarget,
    observed: PublicationEpoch,
) -> Result<PublicationEpochAdmissionGuard, PublicationEpochAdmissionError> {
    let paths = publication_epoch_paths(base, target);
    let lock = try_acquire_epoch_admission_lock(base, &paths)?;
    let current =
        read_publication_epoch(base, target).map_err(PublicationEpochAdmissionError::Epoch)?;
    if current != observed {
        return Err(PublicationEpochAdmissionError::Stale { observed, current });
    }
    Ok(PublicationEpochAdmissionGuard {
        _lock: lock,
        observed,
    })
}

pub(super) fn observe_publication_epoch(
    base: &Path,
    target: &PublicationTarget,
) -> Result<PublicationEpochObservation, PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    reject_epoch_managed_paths(base, &paths, &paths.epoch)?;
    let bytes = match read_bounded_epoch_bytes(&paths.epoch) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Ok(if epoch_sidecar_residue_exists(&paths) {
                PublicationEpochObservation::AbsentWithSidecars
            } else {
                PublicationEpochObservation::AbsentInitial
            });
        }
        Err(ReadEpochBytesError::CorruptState) => {
            return Err(PublicationEpochError::CorruptState { path: paths.epoch });
        }
        Err(ReadEpochBytesError::Io(source)) => {
            return Err(PublicationEpochError::Io {
                path: paths.epoch,
                source,
            })
        }
    };
    parse_epoch_bytes(&paths.epoch, &bytes).map(PublicationEpochObservation::Durable)
}

/// Fence write admission for `target` without advancing the durable epoch.
///
/// Registering the pending advance before taking the lock is what makes concurrent
/// admission fail fast instead of queueing behind the exclusive lock; see
/// [`try_acquire_epoch_admission_lock`]. The returned fence releases both on drop.
pub fn fence_publication_admission(
    base: &Path,
    target: &PublicationTarget,
) -> Result<PublicationAdmissionFence, PublicationEpochError> {
    fence_publication_admission_inner(base, target, false)
}

/// Take the same exclusive admission fence as [`fence_publication_admission`]
/// only if it is free now: no shared admission holder, no pending fence and no
/// unfenced load in flight. Returns `None` instead of waiting, and leaves no
/// registration behind in that case. It never advances the durable epoch.
pub(crate) fn try_fence_publication_admission(
    base: &Path,
    target: &PublicationTarget,
) -> Result<Option<PublicationAdmissionFence>, PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    let lock = open_epoch_lock_file(base, &paths)?;
    // Admission takes its shared lock under this same registry mutex, so the
    // check, the exclusive lock and the registration are one step for it.
    let mut registry = publication_admission_registry().0.lock().unwrap();
    if registry.pending_advances.contains_key(&paths.lock)
        || registry.unfenced_operations.contains_key(&paths.lock)
    {
        return Ok(None);
    }
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(source)) => {
            return Err(PublicationEpochError::Io {
                path: paths.lock.clone(),
                source,
            })
        }
    }
    *registry
        .pending_advances
        .entry(paths.lock.clone())
        .or_insert(0) += 1;
    Ok(Some(PublicationAdmissionFence {
        _lock: lock,
        _pending_advance: PublicationEpochPendingAdvance {
            lock_path: paths.lock,
        },
    }))
}

/// Preserve proven vacancy when a fenced operation can finish without publishing.
/// The pending fence excludes new creators before the existing vacancy owner runs.
pub(crate) fn fence_publication_admission_with_vacancy(
    base: &Path,
    target: &PublicationTarget,
) -> Result<PublicationAdmissionFence, PublicationEpochError> {
    fence_publication_admission_inner(base, target, true)
}

fn fence_publication_admission_inner(
    base: &Path,
    target: &PublicationTarget,
    initialize_vacancy: bool,
) -> Result<PublicationAdmissionFence, PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    let pending_advance = PublicationEpochPendingAdvance::register(paths.lock.clone());
    wait_for_unfenced_publication_operations(&paths.lock);
    let recheck_vacancy = if initialize_vacancy {
        match initialize_vacant_target_epoch(base, target) {
            Ok(()) => false,
            // A first creator can already hold shared admission before its
            // directory exists. Wait for that owner before classifying residue.
            Err(PublicationEpochError::CorruptState { .. }) => true,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    let lock = acquire_epoch_lock(base, &paths)?;
    if recheck_vacancy {
        // A completed creator now has a live target. For guarded copies an
        // absent target's lock-only residue is vacant too; other residue stays refused.
        match initialize_vacant_target_epoch(base, target) {
            Err(PublicationEpochError::CorruptState { .. }) => {
                initialize_locked_vacant_target_epoch(base, target, &paths)?;
            }
            result => result?,
        }
    }
    Ok(PublicationAdmissionFence {
        _lock: lock,
        _pending_advance: pending_advance,
    })
}

/// True while any in-process publication fence — an epoch advance or a tenant
/// quiesce — is registered for `target`.
///
/// This reads the same registry [`try_acquire_epoch_admission_lock`] fails fast on,
/// so write admission and write-side runtime state creation agree on one fact:
/// whether the target is currently fenced.
pub fn publication_admission_is_fenced(base: &Path, target: &PublicationTarget) -> bool {
    let paths = publication_epoch_paths(base, target);
    publication_admission_registry()
        .0
        .lock()
        .unwrap()
        .pending_advances
        .contains_key(&paths.lock)
}

/// Run `operation` only when no publication admission fence is registered.
///
/// A short reservation records that the load path already observed "unfenced".
/// A later tenant quiesce fence registers itself first, blocking new
/// reservations, then waits for existing reservations to finish before it drains
/// live writers.
#[cfg(test)]
pub(crate) fn run_if_publication_admission_unfenced<T>(
    base: &Path,
    target: &PublicationTarget,
    operation: impl FnOnce() -> T,
) -> Option<T> {
    let _reservation = reserve_unfenced_publication_operation(base, target)?;
    Some(operation())
}

/// Reserve before cold I/O. A fenced load must remain unpublished even if
/// its fence ends while the files are being read.
pub(crate) fn reserve_unfenced_publication_operation(
    base: &Path,
    target: &PublicationTarget,
) -> Option<PublicationUnfencedOperation> {
    PublicationUnfencedOperation::try_register(publication_epoch_paths(base, target).lock)
}

/// Hold an existing publication lock for a read-only observation. Never create
/// sidecars from a scrape. Legacy targets without a lock have no safely fenced
/// observation until an ordinary admission establishes one.
pub(crate) fn try_lock_publication_observation(
    base: &Path,
    target: &PublicationTarget,
) -> Result<Option<File>, PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    reject_epoch_managed_paths(base, &paths, &paths.lock)?;
    let io_error = |source| PublicationEpochError::Io {
        path: paths.lock.clone(),
        source,
    };
    run_publication_epoch_open_lock_file_checkpoint_for_test(&paths.lock);
    let metadata = match fs::symlink_metadata(&paths.lock) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    if !metadata.file_type().is_file() {
        return Err(PublicationEpochError::CorruptState { path: paths.lock });
    }
    let file = File::open(&paths.lock).map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(PublicationEpochError::CorruptState { path: paths.lock });
    }
    // Only admission and the nonblocking lock acquisition share the registry
    // critical section; filesystem observation must not stall other targets.
    let registry = publication_admission_registry().0.lock().unwrap();
    if registry.pending_advances.contains_key(&paths.lock) {
        return Ok(None);
    }
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(io_error(error)),
    }
}

impl PublicationAdmissionFence {
    /// Advance only when this already-exclusive admission owner is ready to
    /// publish. No unlock/relock gap and no epoch change on a catch-up retry.
    pub(crate) fn advance_epoch(
        &self,
        base: &Path,
        target: &PublicationTarget,
        expected: PublicationEpoch,
    ) -> Result<(PublicationEpoch, PublicationEpoch), PublicationEpochError> {
        let paths = publication_epoch_paths(base, target);
        if self._pending_advance.lock_path != paths.lock {
            return Err(PublicationEpochError::CorruptState { path: paths.lock });
        }
        let previous = read_publication_epoch(base, target)?;
        if previous != expected {
            return Err(PublicationEpochError::ExpectedMismatch {
                expected,
                actual: previous,
            });
        }
        let advanced = previous
            .0
            .checked_add(1)
            .map(PublicationEpoch)
            .ok_or(PublicationEpochError::Overflow { current: previous })?;
        persist_epoch(base, &paths, advanced)?;
        if read_publication_epoch(base, target)? != advanced {
            return Err(PublicationEpochError::CorruptState { path: paths.epoch });
        }
        Ok((previous, advanced))
    }
}

pub fn compare_and_advance_publication_epoch(
    base: &Path,
    target: &PublicationTarget,
    expected: PublicationEpoch,
) -> Result<PublicationEpochFence, PublicationEpochError> {
    let paths = publication_epoch_paths(base, target);
    let pending_advance = PublicationEpochPendingAdvance::register(paths.lock.clone());
    run_publication_epoch_advance_checkpoint_for_test(target, expected);
    wait_for_unfenced_publication_operations(&paths.lock);
    let lock = acquire_epoch_lock(base, &paths)?;
    let previous = read_publication_epoch(base, target)?;
    if previous != expected {
        return Err(PublicationEpochError::ExpectedMismatch {
            expected,
            actual: previous,
        });
    }
    let advanced = previous
        .0
        .checked_add(1)
        .map(PublicationEpoch)
        .ok_or(PublicationEpochError::Overflow { current: previous })?;

    persist_epoch(base, &paths, advanced)?;
    let persisted = read_publication_epoch(base, target)?;
    if persisted != advanced {
        return Err(PublicationEpochError::CorruptState { path: paths.epoch });
    }

    Ok(PublicationEpochFence {
        _lock: lock,
        _pending_advance: pending_advance,
        previous,
        advanced,
    })
}

#[cfg(test)]
pub(crate) fn set_publication_epoch_advance_checkpoint_hook_for_test(
    hook: impl Fn(&PublicationTarget, PublicationEpoch) + Send + Sync + 'static,
) -> PublicationEpochAdvanceCheckpointHookGuard {
    let mut slot = publication_epoch_advance_checkpoint_hook().lock().unwrap();
    PublicationEpochAdvanceCheckpointHookGuard {
        previous: slot.replace(Arc::new(hook)),
    }
}

#[cfg(test)]
pub(crate) fn set_publication_epoch_admission_lock_checkpoint_hook_for_test(
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> PublicationEpochAdmissionLockCheckpointHookGuard {
    let mut slot = publication_epoch_admission_lock_checkpoint_hook()
        .lock()
        .unwrap();
    PublicationEpochAdmissionLockCheckpointHookGuard {
        previous: slot.replace(Arc::new(hook)),
    }
}

#[cfg(test)]
pub(crate) fn set_publication_epoch_admission_pre_lock_checkpoint_hook_for_test(
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> PublicationEpochAdmissionPreLockCheckpointHookGuard {
    let mut slot = publication_epoch_admission_pre_lock_checkpoint_hook()
        .lock()
        .unwrap();
    PublicationEpochAdmissionPreLockCheckpointHookGuard {
        previous: slot.replace(Arc::new(hook)),
    }
}

#[cfg(test)]
pub(crate) fn set_publication_epoch_open_lock_file_checkpoint_hook_for_test(
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> PublicationEpochOpenLockFileCheckpointHookGuard {
    let mut slot = publication_epoch_open_lock_file_checkpoint_hook()
        .lock()
        .unwrap();
    PublicationEpochOpenLockFileCheckpointHookGuard {
        previous: slot.replace(Arc::new(hook)),
    }
}

#[cfg(test)]
fn publication_epoch_advance_checkpoint_hook(
) -> &'static Mutex<Option<PublicationEpochAdvanceCheckpointHook>> {
    PUBLICATION_EPOCH_ADVANCE_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn publication_epoch_admission_lock_checkpoint_hook(
) -> &'static Mutex<Option<PublicationEpochAdmissionLockCheckpointHook>> {
    PUBLICATION_EPOCH_ADMISSION_LOCK_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn publication_epoch_admission_pre_lock_checkpoint_hook(
) -> &'static Mutex<Option<PublicationEpochAdmissionPreLockCheckpointHook>> {
    PUBLICATION_EPOCH_ADMISSION_PRE_LOCK_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn publication_epoch_open_lock_file_checkpoint_hook(
) -> &'static Mutex<Option<PublicationEpochOpenLockFileCheckpointHook>> {
    PUBLICATION_EPOCH_OPEN_LOCK_FILE_CHECKPOINT_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn run_publication_epoch_advance_checkpoint_for_test(
    target: &PublicationTarget,
    expected: PublicationEpoch,
) {
    let hook = publication_epoch_advance_checkpoint_hook()
        .lock()
        .unwrap()
        .clone();
    if let Some(hook) = hook {
        hook(target, expected);
    }
}

#[cfg(test)]
fn run_publication_epoch_admission_lock_checkpoint_for_test(lock_path: &Path) {
    let hook = publication_epoch_admission_lock_checkpoint_hook()
        .lock()
        .unwrap()
        .clone();
    if let Some(hook) = hook {
        hook(lock_path);
    }
}

#[cfg(test)]
fn run_publication_epoch_admission_pre_lock_checkpoint_for_test(lock_path: &Path) {
    let hook = publication_epoch_admission_pre_lock_checkpoint_hook()
        .lock()
        .unwrap()
        .clone();
    if let Some(hook) = hook {
        hook(lock_path);
    }
}

#[cfg(test)]
fn run_publication_epoch_open_lock_file_checkpoint_for_test(lock_path: &Path) {
    let hook = publication_epoch_open_lock_file_checkpoint_hook()
        .lock()
        .unwrap()
        .clone();
    if let Some(hook) = hook {
        hook(lock_path);
    }
}

#[cfg(not(test))]
fn run_publication_epoch_advance_checkpoint_for_test(
    _target: &PublicationTarget,
    _expected: PublicationEpoch,
) {
}

#[cfg(not(test))]
fn run_publication_epoch_admission_lock_checkpoint_for_test(_lock_path: &Path) {}

#[cfg(not(test))]
fn run_publication_epoch_admission_pre_lock_checkpoint_for_test(_lock_path: &Path) {}

#[cfg(not(test))]
fn run_publication_epoch_open_lock_file_checkpoint_for_test(_lock_path: &Path) {}

impl PublicationPaths {
    pub fn epoch_path(&self) -> PathBuf {
        publication_epoch_paths_for_target_path(&self.target).epoch
    }

    pub fn epoch_temp_path(&self) -> PathBuf {
        publication_epoch_paths_for_target_path(&self.target).temp
    }

    pub fn epoch_lock_path(&self) -> PathBuf {
        publication_epoch_paths_for_target_path(&self.target).lock
    }
}

impl fmt::Display for PublicationEpochError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CorruptState { path } => {
                write!(
                    formatter,
                    "corrupt publication epoch state at {}",
                    path.display()
                )
            }
            Self::ExpectedMismatch { expected, actual } => write!(
                formatter,
                "publication epoch mismatch: expected {}, actual {}",
                expected.0, actual.0
            ),
            Self::Overflow { current } => {
                write!(
                    formatter,
                    "publication epoch {} cannot be advanced",
                    current.0
                )
            }
            Self::Io { path, source } => {
                write!(
                    formatter,
                    "publication epoch I/O failed at {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for PublicationEpochError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn publication_epoch_paths(base: &Path, target: &PublicationTarget) -> PublicationEpochPaths {
    publication_epoch_paths_for_target_path(&base.join(target.as_str()))
}

enum ReadEpochBytesError {
    CorruptState,
    Io(io::Error),
}

fn read_bounded_epoch_bytes(path: &Path) -> Result<Option<Vec<u8>>, ReadEpochBytesError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(ReadEpochBytesError::Io(source)),
    };
    if metadata.len() > MAX_CANONICAL_EPOCH_BYTES {
        return Err(ReadEpochBytesError::CorruptState);
    }

    let file = File::open(path).map_err(ReadEpochBytesError::Io)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_CANONICAL_EPOCH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ReadEpochBytesError::Io)?;
    if bytes.len() as u64 > MAX_CANONICAL_EPOCH_BYTES {
        return Err(ReadEpochBytesError::CorruptState);
    }
    Ok(Some(bytes))
}

fn parse_epoch_bytes(path: &Path, bytes: &[u8]) -> Result<PublicationEpoch, PublicationEpochError> {
    let raw = std::str::from_utf8(bytes).map_err(|_| PublicationEpochError::CorruptState {
        path: path.to_path_buf(),
    })?;
    if !is_canonical_epoch_encoding(raw) {
        return Err(PublicationEpochError::CorruptState {
            path: path.to_path_buf(),
        });
    }
    raw.parse::<u64>()
        .map(PublicationEpoch)
        .map_err(|_| PublicationEpochError::CorruptState {
            path: path.to_path_buf(),
        })
}

fn is_canonical_epoch_encoding(raw: &str) -> bool {
    if raw == "0" {
        return true;
    }
    raw.as_bytes()
        .first()
        .is_some_and(|first| matches!(first, b'1'..=b'9'))
        && raw.bytes().all(|byte| byte.is_ascii_digit())
}

fn acquire_epoch_lock(
    base: &Path,
    paths: &PublicationEpochPaths,
) -> Result<File, PublicationEpochError> {
    let file = open_epoch_lock_file(base, paths)?;
    file.lock().map_err(|source| PublicationEpochError::Io {
        path: paths.lock.clone(),
        source,
    })?;
    Ok(file)
}

fn open_epoch_lock_file(
    base: &Path,
    paths: &PublicationEpochPaths,
) -> Result<File, PublicationEpochError> {
    reject_epoch_managed_paths(base, paths, &paths.lock)?;
    run_publication_epoch_open_lock_file_checkpoint_for_test(&paths.lock);
    if let Some(parent) = paths.lock.parent() {
        fs::create_dir_all(parent).map_err(|source| PublicationEpochError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    reject_epoch_managed_paths(base, paths, &paths.lock)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&paths.lock)
        .map_err(|source| PublicationEpochError::Io {
            path: paths.lock.clone(),
            source,
        })
}

fn try_acquire_epoch_admission_lock(
    base: &Path,
    paths: &PublicationEpochPaths,
) -> Result<File, PublicationEpochAdmissionError> {
    let file = open_epoch_lock_file(base, paths).map_err(PublicationEpochAdmissionError::Epoch)?;
    let registry = publication_admission_registry().0.lock().unwrap();
    if registry.pending_advances.contains_key(&paths.lock) {
        return Err(PublicationEpochAdmissionError::Busy);
    }
    run_publication_epoch_admission_pre_lock_checkpoint_for_test(&paths.lock);
    file.try_lock_shared().map_err(|source| match source {
        std::fs::TryLockError::WouldBlock => PublicationEpochAdmissionError::Busy,
        std::fs::TryLockError::Error(source) => {
            PublicationEpochAdmissionError::Epoch(PublicationEpochError::Io {
                path: paths.lock.clone(),
                source,
            })
        }
    })?;
    drop(registry);
    run_publication_epoch_admission_lock_checkpoint_for_test(&paths.lock);
    Ok(file)
}

impl PublicationEpochPendingAdvance {
    fn register(lock_path: PathBuf) -> Self {
        let mut registry = publication_admission_registry().0.lock().unwrap();
        *registry
            .pending_advances
            .entry(lock_path.clone())
            .or_insert(0) += 1;
        Self { lock_path }
    }
}

impl Drop for PublicationEpochPendingAdvance {
    fn drop(&mut self) {
        let (registry, condvar) = publication_admission_registry();
        let mut registry = registry.lock().unwrap();
        let Some(count) = registry.pending_advances.get_mut(&self.lock_path) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            registry.pending_advances.remove(&self.lock_path);
        }
        condvar.notify_all();
    }
}

impl PublicationUnfencedOperation {
    fn try_register(lock_path: PathBuf) -> Option<Self> {
        let mut registry = publication_admission_registry().0.lock().unwrap();
        if registry.pending_advances.contains_key(&lock_path) {
            return None;
        }
        *registry
            .unfenced_operations
            .entry(lock_path.clone())
            .or_insert(0) += 1;
        Some(Self { lock_path })
    }
}

impl Drop for PublicationUnfencedOperation {
    fn drop(&mut self) {
        let (registry, condvar) = publication_admission_registry();
        let mut registry = registry.lock().unwrap();
        let Some(count) = registry.unfenced_operations.get_mut(&self.lock_path) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            registry.unfenced_operations.remove(&self.lock_path);
        }
        condvar.notify_all();
    }
}

fn wait_for_unfenced_publication_operations(lock_path: &Path) {
    let (registry, condvar) = publication_admission_registry();
    let mut registry = registry.lock().unwrap();
    while registry.unfenced_operations.contains_key(lock_path) {
        registry = condvar.wait(registry).unwrap();
    }
}

fn publication_admission_registry() -> &'static (Mutex<PublicationAdmissionRegistry>, Condvar) {
    PUBLICATION_ADMISSION_REGISTRY.get_or_init(|| {
        (
            Mutex::new(PublicationAdmissionRegistry::default()),
            Condvar::new(),
        )
    })
}

fn persist_epoch(
    base: &Path,
    paths: &PublicationEpochPaths,
    epoch: PublicationEpoch,
) -> Result<(), PublicationEpochError> {
    reject_epoch_managed_paths(base, paths, &paths.temp)?;
    let parent = paths
        .epoch
        .parent()
        .ok_or_else(|| PublicationEpochError::Io {
            path: paths.epoch.clone(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "epoch path has no parent"),
        })?;
    fs::create_dir_all(parent).map_err(|source| PublicationEpochError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    write_epoch_temp(paths, epoch)?;
    fsync_file(&paths.temp).map_err(|source| PublicationEpochError::Io {
        path: paths.temp.clone(),
        source,
    })?;
    rename_with_transient_retry(&paths.temp, &paths.epoch).map_err(|source| {
        PublicationEpochError::Io {
            path: paths.epoch.clone(),
            source,
        }
    })?;
    fsync_dir(parent).map_err(|source| PublicationEpochError::Io {
        path: parent.to_path_buf(),
        source,
    })
}

fn write_epoch_temp(
    paths: &PublicationEpochPaths,
    epoch: PublicationEpoch,
) -> Result<(), PublicationEpochError> {
    let mut file = File::create(&paths.temp).map_err(|source| PublicationEpochError::Io {
        path: paths.temp.clone(),
        source,
    })?;
    write!(file, "{}", epoch.0).map_err(|source| PublicationEpochError::Io {
        path: paths.temp.clone(),
        source,
    })
}

fn reject_epoch_managed_paths(
    base: &Path,
    paths: &PublicationEpochPaths,
    active_path: &Path,
) -> Result<(), PublicationEpochError> {
    reject_symlinked_managed_path_components(base, active_path, "publication epoch").map_err(
        |source| PublicationEpochError::Io {
            path: active_path.to_path_buf(),
            source,
        },
    )?;
    for path in [&paths.epoch, &paths.temp, &paths.lock] {
        reject_symlinked_managed_path_components(base, path, "publication epoch").map_err(
            |source| PublicationEpochError::Io {
                path: active_path.to_path_buf(),
                source,
            },
        )?;
    }
    Ok(())
}

fn epoch_sidecar_residue_exists(paths: &PublicationEpochPaths) -> bool {
    paths.temp.exists() || paths.lock.exists()
}
