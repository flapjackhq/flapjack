//! Stub summary for engine/src/index/manager/publication/fault.rs.
use super::fsops::{fsync_dir, fsync_file, rename_with_transient_retry};
use super::{invalid_publication, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Deterministic publication checkpoint used by the shared fault hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationFaultPoint {
    #[cfg(test)]
    NoFault,
    BeforeStagingDigest,
    DuringStagingSync,
    DuringPrepareJournalWrite,
    AfterPrepareJournalRename,
    AfterPrepareJournal,
    AfterTargetBackup,
    AfterRepairTargetRename,
    AfterStagingPromote,
    BeforeCommitJournal,
    DuringCommitJournalWrite,
    AfterCommitJournalRename,
    CommitDurable,
    AfterCommitJournal,
    #[cfg(test)]
    BeforeSourceCleanup,
    DuringRollbackJournalWrite,
    AfterRollbackJournalRename,
    AfterRollbackJournal,
    DuringCleanup,
    DuringQuarantine,
}

pub(crate) type PublicationCheckpoint = PublicationFaultPoint;

/// One observable publication filesystem operation or state-machine checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublicationOperation {
    Checkpoint(PublicationCheckpoint),
    CreateDirectory(PathBuf),
    Digest(PathBuf),
    WriteFile(PathBuf),
    CopyFile { from: PathBuf, to: PathBuf },
    SyncFile(PathBuf),
    Rename { from: PathBuf, to: PathBuf },
    SyncDirectory(PathBuf),
    Remove(PathBuf),
}

pub(crate) trait PublicationFaultHook {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()>;
}

struct NoPublicationFaults;

impl PublicationFaultHook for NoPublicationFaults {
    fn before_operation(&self, _operation: &PublicationOperation) -> Result<()> {
        Ok(())
    }
}

static NO_PUBLICATION_FAULTS: NoPublicationFaults = NoPublicationFaults;

pub(super) struct PublicationIo<'a> {
    faults: &'a dyn PublicationFaultHook,
}

impl PublicationIo<'static> {
    pub(super) fn production() -> Self {
        Self {
            faults: &NO_PUBLICATION_FAULTS,
        }
    }
}

impl<'a> PublicationIo<'a> {
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn with_faults(faults: &'a dyn PublicationFaultHook) -> Self {
        Self { faults }
    }

    pub(super) fn checkpoint(&self, checkpoint: PublicationCheckpoint) -> Result<()> {
        self.check(PublicationOperation::Checkpoint(checkpoint))
    }

    pub(super) fn before_digest(&self, path: &Path) -> Result<()> {
        self.check(PublicationOperation::Digest(path.to_path_buf()))
    }

    pub(super) fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.check(PublicationOperation::CreateDirectory(path.to_path_buf()))?;
        fs::create_dir_all(path)?;
        Ok(())
    }

    pub(super) fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.check(PublicationOperation::WriteFile(path.to_path_buf()))?;
        fs::write(path, bytes)?;
        Ok(())
    }

    pub(super) fn copy_file(&self, from: &Path, to: &Path) -> Result<()> {
        self.check(PublicationOperation::CopyFile {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        })?;
        fs::copy(from, to)?;
        Ok(())
    }

    pub(super) fn sync_file(&self, path: &Path) -> Result<()> {
        self.check(PublicationOperation::SyncFile(path.to_path_buf()))?;
        fsync_file(path)?;
        Ok(())
    }

    pub(super) fn sync_dir(&self, path: &Path) -> Result<()> {
        self.check(PublicationOperation::SyncDirectory(path.to_path_buf()))?;
        fsync_dir(path)?;
        Ok(())
    }

    /// TODO: Document PublicationIo.rename.
    pub(super) fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        if let Some(parent) = to.parent() {
            self.create_dir_all(parent)?;
        }
        self.check(PublicationOperation::Rename {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        })?;
        rename_with_transient_retry(from, to)?;
        self.sync_dir(require_parent(from)?)?;
        let to_parent = require_parent(to)?;
        if require_parent(from)? != to_parent {
            self.sync_dir(to_parent)?;
        }
        Ok(())
    }

    pub(super) fn remove_if_exists(&self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        self.check(PublicationOperation::Remove(path.to_path_buf()))?;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        self.sync_dir(require_parent(path)?)
    }

    pub(super) fn remove_file(&self, path: &Path) -> Result<()> {
        self.check(PublicationOperation::Remove(path.to_path_buf()))?;
        fs::remove_file(path)?;
        Ok(())
    }

    pub(super) fn remove_dir_if_empty(&self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() || fs::read_dir(path)?.next().transpose()?.is_some() {
            return Ok(());
        }
        self.check(PublicationOperation::Remove(path.to_path_buf()))?;
        fs::remove_dir(path)?;
        self.sync_dir(require_parent(path)?)
    }

    fn check(&self, operation: PublicationOperation) -> Result<()> {
        self.faults.before_operation(&operation)
    }
}

#[cfg(feature = "test-support")]
pub(crate) struct PanicAtCheckpoint {
    fault: PublicationFaultPoint,
}

#[cfg(feature = "test-support")]
impl PanicAtCheckpoint {
    pub(crate) fn new(fault: PublicationFaultPoint) -> Self {
        Self { fault }
    }
}

#[cfg(feature = "test-support")]
impl PublicationFaultHook for PanicAtCheckpoint {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        if matches!(operation, PublicationOperation::Checkpoint(actual) if *actual == self.fault) {
            panic!("simulated publication crash at {:?}", self.fault);
        }
        Ok(())
    }
}

/// Run a test's action when a publication reaches one checkpoint.
#[cfg(feature = "test-support")]
pub(crate) struct ActionAtCheckpoint {
    point: PublicationFaultPoint,
    action: std::sync::Arc<dyn Fn() + Send + Sync>,
}

#[cfg(feature = "test-support")]
impl ActionAtCheckpoint {
    pub(crate) fn new(
        point: PublicationFaultPoint,
        action: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self { point, action }
    }
}

#[cfg(feature = "test-support")]
impl PublicationFaultHook for ActionAtCheckpoint {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        if matches!(operation, PublicationOperation::Checkpoint(actual) if *actual == self.point) {
            (self.action)();
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) struct CheckpointFaultHook {
    fault: PublicationFaultPoint,
}

#[cfg(test)]
impl CheckpointFaultHook {
    pub(super) fn new(fault: PublicationFaultPoint) -> Self {
        Self { fault }
    }
}

#[cfg(test)]
impl PublicationFaultHook for CheckpointFaultHook {
    /// TODO: Document CheckpointFaultHook.before_operation.
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        let PublicationOperation::Checkpoint(actual) = operation else {
            return Ok(());
        };
        let should_fail = *actual == self.fault
            || matches!(
                (self.fault, *actual),
                (
                    PublicationFaultPoint::AfterRollbackJournal,
                    PublicationFaultPoint::AfterStagingPromote
                ) | (
                    PublicationFaultPoint::DuringQuarantine,
                    PublicationFaultPoint::AfterStagingPromote
                        | PublicationFaultPoint::AfterRollbackJournal
                )
            );
        if should_fail && self.fault != PublicationFaultPoint::NoFault {
            Err(injected_fault(operation))
        } else {
            Ok(())
        }
    }
}

/// A hook that a test registers for one data root, so the manager's own
/// lifecycle activations and runtime repairs run under it unchanged.
#[cfg(test)]
pub(crate) type SharedPublicationFaultHook = std::sync::Arc<dyn PublicationFaultHook + Send + Sync>;

#[cfg(test)]
static BASE_HOOKS: std::sync::Mutex<Vec<(PathBuf, SharedPublicationFaultHook)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) struct BaseHookGuard(PathBuf);

#[cfg(test)]
impl Drop for BaseHookGuard {
    fn drop(&mut self) {
        let mut hooks = BASE_HOOKS.lock().unwrap_or_else(|error| error.into_inner());
        hooks.retain(|(base, _)| base != &self.0);
    }
}

#[cfg(test)]
pub(crate) fn set_publication_hook_for_test(
    base: &Path,
    hook: SharedPublicationFaultHook,
) -> BaseHookGuard {
    let mut hooks = BASE_HOOKS.lock().unwrap();
    hooks.retain(|(registered, _)| registered != base);
    hooks.push((base.to_path_buf(), hook));
    BaseHookGuard(base.to_path_buf())
}

#[cfg(test)]
pub(crate) fn publication_hook_for_test(base: &Path) -> Option<SharedPublicationFaultHook> {
    let hooks = BASE_HOOKS.lock().unwrap_or_else(|error| error.into_inner());
    hooks
        .iter()
        .find(|(registered, _)| registered == base)
        .map(|(_, hook)| std::sync::Arc::clone(hook))
}

#[cfg(test)]
pub(crate) struct PublicationFaultScript {
    fail_at: std::collections::BTreeSet<usize>,
    operations: std::cell::RefCell<Vec<PublicationOperation>>,
}

#[cfg(test)]
impl PublicationFaultScript {
    pub(crate) fn recording() -> Self {
        Self {
            fail_at: std::collections::BTreeSet::new(),
            operations: std::cell::RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn failing_at(operation_index: usize) -> Self {
        Self {
            fail_at: [operation_index].into_iter().collect(),
            operations: std::cell::RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn operations(&self) -> Vec<PublicationOperation> {
        self.operations.borrow().clone()
    }
}

#[cfg(test)]
impl PublicationFaultHook for PublicationFaultScript {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        let operation_index = self.operations.borrow().len();
        self.operations.borrow_mut().push(operation.clone());
        if self.fail_at.contains(&operation_index) {
            Err(injected_fault(operation))
        } else {
            Ok(())
        }
    }
}

fn require_parent(path: &Path) -> Result<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid_publication(format!("path '{}' has no parent", path.display())))
}

#[cfg(test)]
fn injected_fault(operation: &PublicationOperation) -> crate::error::FlapjackError {
    invalid_publication(format!("injected publication fault before {operation:?}"))
}
