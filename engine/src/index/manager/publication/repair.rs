//! Stub summary for engine/src/index/manager/publication/repair.rs.
use super::digest::tenant_tree_digest;
use super::epoch::{
    fence_publication_admission, observe_publication_epoch, PublicationEpochObservation,
};
use super::executor::{
    artifact_digest, capture_journaled_sidecars, cleanup_publication_residue, copy_path_durably,
    persist_journal, promote_journaled_sidecars, remove_path_if_exists, rename_path,
    resolved_artifact_paths, restore_journaled_sidecars, sidecar_backup_path,
    validate_manifest_entries, JournalWritePhase,
};
#[cfg(test)]
use super::fault::{CheckpointFaultHook, PublicationFaultHook};
use super::fault::{PublicationFaultPoint, PublicationIo};
use super::fsops::{reject_symlinked_managed_path, reject_symlinked_managed_path_components};
use super::load_lock::with_live_name_held;
use super::{
    invalid_publication, relative_path_evidence, ContentDigest, PublicationArtifactManifest,
    PublicationEvent, PublicationJournal, PublicationPaths, PublicationPhase, PublicationTarget,
    PublicationTransactionId, Result, TantivyManagedInventory,
};
use std::fs;
use std::path::{Path, PathBuf};

/// Validity of the canonical journal. A temporary journal is never authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairJournalEvidence {
    Valid,
    Missing,
    Corrupt,
}

/// Digest evidence observed for one publication tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairArtifactEvidence {
    Missing,
    MatchesOld,
    MatchesNew,
    /// The tree matches the journaled new-content digest, but its strict
    /// `committed_seq` does not equal the fenced publication watermark.
    StrictWatermarkMismatch,
    Mismatch,
    Unreadable,
    /// An empty tree where the journal records no prior target. In the target
    /// position this is the still-held reservation of a create-only activation that
    /// crashed before promoting; in the staging or backup position it carries no
    /// reservation meaning and is simply an empty tree.
    ///
    /// This is only distinguishable from real content because a prior tree would
    /// have been digested into `prior_digest`. An empty tree recorded against a
    /// prior digest is data loss, not a reservation, and stays [`Self::Mismatch`].
    Reservation,
    /// The pre-journal mutation ordering proves the live target was never renamed,
    /// but no canonical journal exists yet to provide old/new digest labels.
    StructurallyProvenOld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairEpochEvidence {
    UnfencedOrLegacy,
    FencedMatch,
    FencedMissing,
    FencedMismatch,
    PreJournalAdvanced,
}

/// Immutable evidence consumed by the publication repair decision table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairEvidence {
    pub journal: RepairJournalEvidence,
    pub phase: PublicationPhase,
    pub target: RepairArtifactEvidence,
    pub backup: RepairArtifactEvidence,
    pub staging: RepairArtifactEvidence,
    pub manifest_valid: bool,
    pub journal_temp_present: bool,
    pub epoch: RepairEpochEvidence,
}

impl RepairEvidence {
    /// Construct evidence backed by a valid canonical journal and manifest.
    pub fn valid(
        phase: PublicationPhase,
        target: RepairArtifactEvidence,
        backup: RepairArtifactEvidence,
        staging: RepairArtifactEvidence,
    ) -> Self {
        Self {
            journal: RepairJournalEvidence::Valid,
            phase,
            target,
            backup,
            staging,
            manifest_valid: true,
            journal_temp_present: false,
            epoch: RepairEpochEvidence::UnfencedOrLegacy,
        }
    }
}

/// The only actions repair may select after inspecting all evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairDecision {
    None,
    Complete,
    Rollback,
    Cleanup,
    Quarantine,
}

pub(super) struct RepairOutcome {
    pub decision: RepairDecision,
    pub live_target_proven: bool,
    pub live_target_mutated: bool,
}

/// Select exactly one bounded repair action without mutating the filesystem.
pub fn decide_publication_repair(evidence: RepairEvidence) -> RepairDecision {
    if evidence.journal == RepairJournalEvidence::Missing
        && (evidence.epoch == RepairEpochEvidence::PreJournalAdvanced
            || (evidence.epoch == RepairEpochEvidence::UnfencedOrLegacy
                && evidence.journal_temp_present))
    {
        // In the pre-journal window the live target was never renamed. That makes
        // residue cleanup safe both for the unfenced legacy path and for the
        // fenced path after `E_new` advanced but before the prepared journal
        // became durable.
        return decide_pre_journal_missing(evidence);
    }
    if evidence.journal != RepairJournalEvidence::Valid || !evidence.manifest_valid {
        return RepairDecision::Quarantine;
    }
    if matches!(
        evidence.epoch,
        RepairEpochEvidence::FencedMissing | RepairEpochEvidence::FencedMismatch
    ) {
        return RepairDecision::Quarantine;
    }
    if [evidence.target, evidence.backup, evidence.staging]
        .into_iter()
        .any(is_untrusted_artifact)
    {
        return RepairDecision::Quarantine;
    }

    let decision = match evidence.phase {
        PublicationPhase::Prepared => decide_prepared(evidence),
        PublicationPhase::Committed => decide_committed(evidence),
        PublicationPhase::RolledBack => decide_rolled_back(evidence),
        PublicationPhase::Quarantined => RepairDecision::Quarantine,
    };
    if decision == RepairDecision::None && evidence.journal_temp_present {
        RepairDecision::Cleanup
    } else {
        decision
    }
}

/// Repair one node-local publication transaction from durable journal evidence.
pub fn repair_publication(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
) -> Result<RepairDecision> {
    repair_publication_outcome(base, target, transaction_id, resolved_manifest, inventory)
        .map(|outcome| outcome.decision)
}

/// TODO: Document repair_publication_outcome.
pub(super) fn repair_publication_outcome(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
) -> Result<RepairOutcome> {
    let _repair_fence = fence_publication_admission(base, &target).map_err(|error| {
        invalid_publication(format!("publication repair target fence failed: {error}"))
    })?;
    let epoch = observe_publication_epoch(base, &target)
        .map_err(|error| invalid_publication(error.to_string()))?;
    repair_publication_outcome_with_epoch(
        base,
        target,
        transaction_id,
        resolved_manifest,
        inventory,
        epoch,
    )
}

pub(super) fn repair_publication_outcome_with_epoch(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    epoch: PublicationEpochObservation,
) -> Result<RepairOutcome> {
    let paths = PublicationPaths::new(base, &target, &transaction_id);
    if super::snapshot_adoption::publication_runtime_is_adopted(base, &paths, epoch)? {
        return Ok(RepairOutcome {
            decision: RepairDecision::None,
            live_target_proven: true,
            live_target_mutated: false,
        });
    }
    #[cfg(test)]
    let hook = super::fault::publication_hook_for_test(base);
    #[cfg(test)]
    let io = match hook.as_deref() {
        Some(hook) => PublicationIo::with_faults(hook),
        None => PublicationIo::production(),
    };
    #[cfg(not(test))]
    let io = PublicationIo::production();
    let outcome = repair_publication_inner(
        base,
        target,
        transaction_id,
        resolved_manifest,
        inventory,
        epoch,
        &io,
    )?;
    if outcome.live_target_proven {
        super::snapshot_adoption::adopt_repaired_publication(base, &paths)?;
    }
    Ok(outcome)
}

/// TODO: Document repair_publication_for_test.
#[cfg(test)]
pub(crate) fn repair_publication_for_test(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    fault: PublicationFaultPoint,
) -> Result<RepairDecision> {
    let faults = CheckpointFaultHook::new(fault);
    let io = PublicationIo::with_faults(&faults);
    let epoch = observe_publication_epoch(base, &target)
        .map_err(|error| invalid_publication(error.to_string()))?;
    repair_publication_inner(
        base,
        target,
        transaction_id,
        resolved_manifest,
        inventory,
        epoch,
        &io,
    )
    .map(|outcome| outcome.decision)
}

/// TODO: Document repair_publication_with_faults_for_test.
#[cfg(test)]
pub(crate) fn repair_publication_with_faults_for_test(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    faults: &dyn PublicationFaultHook,
) -> Result<RepairDecision> {
    let io = PublicationIo::with_faults(faults);
    let epoch = observe_publication_epoch(base, &target)
        .map_err(|error| invalid_publication(error.to_string()))?;
    repair_publication_inner(
        base,
        target,
        transaction_id,
        resolved_manifest,
        inventory,
        epoch,
        &io,
    )
    .map(|outcome| outcome.decision)
}

/// TODO: Document repair_publication_inner.
fn repair_publication_inner(
    base: &Path,
    target: PublicationTarget,
    transaction_id: PublicationTransactionId,
    resolved_manifest: PublicationArtifactManifest,
    inventory: &TantivyManagedInventory,
    epoch: PublicationEpochObservation,
    io: &PublicationIo<'_>,
) -> Result<RepairOutcome> {
    let paths = PublicationPaths::new(base, &target, &transaction_id);
    let journal_temp = journal_temp_path(&paths);
    validate_repair_managed_paths(base, &paths, &journal_temp)?;
    let inspected = inspect_publication_repair(RepairInspectionContext {
        paths: &paths,
        target: &target,
        transaction_id: &transaction_id,
        resolved_manifest: &resolved_manifest,
        inventory,
        journal_temp_present: journal_temp.exists(),
        epoch,
        io,
    })?;
    let decision = constrain_prepared_repair_decision(
        decide_publication_repair(inspected.evidence),
        inspected.evidence,
        inspected.journal.as_ref(),
    );
    let live_target_mutated = match decision {
        RepairDecision::Complete => paths.staging.exists(),
        RepairDecision::Rollback => paths.backup.exists(),
        RepairDecision::None | RepairDecision::Cleanup | RepairDecision::Quarantine => false,
    };
    let target_was_proven = matches!(
        inspected.evidence.target,
        RepairArtifactEvidence::MatchesOld | RepairArtifactEvidence::MatchesNew
    );
    let pre_journal_target_proven = matches!(
        (
            inspected.evidence.epoch,
            inspected.evidence.target,
            inspected.evidence.journal_temp_present
        ),
        (
            RepairEpochEvidence::PreJournalAdvanced,
            RepairArtifactEvidence::StructurallyProvenOld,
            _
        ) | (
            RepairEpochEvidence::UnfencedOrLegacy,
            RepairArtifactEvidence::StructurallyProvenOld,
            true
        )
    );
    let prior_target_existed = inspected
        .journal
        .as_ref()
        .is_some_and(|journal| journal.prior_digest.is_some());
    match decision {
        RepairDecision::None => {}
        RepairDecision::Complete => {
            let manifest = validated_repair_manifest(
                require_valid_journal(inspected.journal.as_ref())?,
                &resolved_manifest,
            )?;
            complete_publication_repair(&paths, inspected.journal.as_ref(), &manifest, io)?
        }
        RepairDecision::Rollback => {
            let manifest = validated_repair_manifest(
                require_valid_journal(inspected.journal.as_ref())?,
                &resolved_manifest,
            )?;
            rollback_publication_repair(&paths, inspected.journal.as_ref(), &manifest, io)?
        }
        RepairDecision::Cleanup => cleanup_repair_residue(&paths, &journal_temp, io)?,
        RepairDecision::Quarantine => {
            quarantine_repair_evidence(&paths, &journal_temp, inspected.journal.as_ref(), io)?
        }
    }
    let live_target_proven = match decision {
        RepairDecision::Complete => paths.target.exists(),
        RepairDecision::Rollback => prior_target_existed && paths.target.exists(),
        RepairDecision::None | RepairDecision::Cleanup => {
            (target_was_proven || pre_journal_target_proven) && paths.target.exists()
        }
        RepairDecision::Quarantine => {
            evidence_allows_quarantined_live_target(inspected.evidence) && paths.target.exists()
        }
    };
    Ok(RepairOutcome {
        decision,
        live_target_proven,
        live_target_mutated,
    })
}

fn constrain_prepared_repair_decision(
    decision: RepairDecision,
    evidence: RepairEvidence,
    journal: Option<&PublicationJournal>,
) -> RepairDecision {
    if decision == RepairDecision::Complete
        && evidence.phase == PublicationPhase::Prepared
        && evidence.staging == RepairArtifactEvidence::MatchesNew
        && journal.is_some_and(|journal| journal.crawler_completion.is_some())
    {
        // A prepared crawler journal proves admission only in the crashed
        // process. If staging still exists, repair would be the first actor to
        // publish it without a live cancel/deadline/terminal guard. Roll back;
        // the post-promotion state has no staging tree and remains completable.
        return RepairDecision::Rollback;
    }
    if decision == RepairDecision::Quarantine
        && evidence.phase == PublicationPhase::Prepared
        && evidence.target == RepairArtifactEvidence::MatchesNew
        && evidence.backup == RepairArtifactEvidence::Missing
        && evidence.staging == RepairArtifactEvidence::Missing
        && journal.is_some_and(|journal| journal.prior_digest.is_none())
    {
        // The prepared digest proves the populated staging tree completed its
        // one atomic rename into an absent target. Finishing the journal records
        // that already-visible generation; rollback would erase a publication
        // whose filesystem commit point has already passed.
        return RepairDecision::Complete;
    }
    if decision == RepairDecision::Quarantine
        && evidence.phase == PublicationPhase::Prepared
        && evidence.target == RepairArtifactEvidence::Missing
        && evidence.backup == RepairArtifactEvidence::Missing
        && matches!(
            evidence.staging,
            RepairArtifactEvidence::MatchesNew | RepairArtifactEvidence::Missing
        )
        && journal.is_some_and(|journal| journal.prior_digest.is_none())
    {
        // Create-only has no visible reservation anymore. A crash before the
        // staging rename therefore leaves the target and backup absent while the
        // prepared journal proves there was no prior tree. The only safe outcome
        // is to discard the unacknowledged staged generation; quarantining it
        // would retain permanent transaction residue for a fully understood state.
        return RepairDecision::Rollback;
    }
    decision
}

/// TODO: Document validate_repair_managed_paths.
fn validate_repair_managed_paths(
    base: &Path,
    paths: &PublicationPaths,
    journal_temp: &Path,
) -> Result<()> {
    for path in [
        &paths.target,
        &paths.staging,
        &paths.backup,
        &paths.journal,
        &paths.quarantine,
        journal_temp,
    ] {
        reject_symlinked_managed_path_components(base, path, "publication repair managed")?;
    }
    Ok(())
}

/// TODO: Document validated_repair_manifest.
fn validated_repair_manifest(
    journal: &PublicationJournal,
    resolved: &PublicationArtifactManifest,
) -> Result<PublicationArtifactManifest> {
    validate_manifest_layout(&journal.artifact_manifest, resolved)?;
    let mut validated = resolved.clone();
    for (entry, persisted) in validated
        .entries
        .iter_mut()
        .zip(&journal.artifact_manifest.entries)
    {
        entry.original_digest = persisted.original_digest.clone();
        entry.promoted_digest = persisted.promoted_digest.clone();
    }
    Ok(validated)
}

struct InspectedRepair {
    evidence: RepairEvidence,
    journal: Option<PublicationJournal>,
}

struct RepairInspectionContext<'a> {
    paths: &'a PublicationPaths,
    target: &'a PublicationTarget,
    transaction_id: &'a PublicationTransactionId,
    resolved_manifest: &'a PublicationArtifactManifest,
    inventory: &'a TantivyManagedInventory,
    journal_temp_present: bool,
    epoch: PublicationEpochObservation,
    io: &'a PublicationIo<'a>,
}

/// TODO: Document inspect_publication_repair.
fn inspect_publication_repair(context: RepairInspectionContext<'_>) -> Result<InspectedRepair> {
    let RepairInspectionContext {
        paths,
        target,
        transaction_id,
        resolved_manifest,
        inventory,
        journal_temp_present,
        epoch,
        io,
    } = context;
    let raw_journal = match fs::read_to_string(&paths.journal) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let target = classify_pre_journal_target(&paths.target, io);
            let backup = classify_pre_journal_residue(&paths.backup, io);
            let staging = classify_pre_journal_residue(&paths.staging, io);
            return Ok(InspectedRepair {
                evidence: RepairEvidence {
                    journal: RepairJournalEvidence::Missing,
                    phase: PublicationPhase::Prepared,
                    target,
                    backup,
                    staging,
                    manifest_valid: true,
                    journal_temp_present,
                    epoch: pre_journal_epoch_evidence(epoch, paths),
                },
                journal: None,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let journal = match PublicationJournal::from_recovery_json(&raw_journal) {
        Ok(journal) => journal,
        Err(_) => {
            return Ok(InspectedRepair {
                evidence: RepairEvidence {
                    journal: RepairJournalEvidence::Corrupt,
                    phase: PublicationPhase::Prepared,
                    target: RepairArtifactEvidence::Missing,
                    backup: RepairArtifactEvidence::Missing,
                    staging: RepairArtifactEvidence::Missing,
                    manifest_valid: false,
                    journal_temp_present,
                    epoch: RepairEpochEvidence::UnfencedOrLegacy,
                },
                journal: None,
            });
        }
    };

    let manifest_valid = validate_repair_journal(paths, target, transaction_id, &journal)
        .and_then(|_| validate_manifest_entries(&resolved_manifest.entries))
        .and_then(|_| validate_manifest_layout(&journal.artifact_manifest, resolved_manifest))
        .and_then(|_| validate_manifest_artifacts(paths, &journal, resolved_manifest, io))
        .is_ok();
    let target = classify_tree_evidence(&paths.target, &journal, inventory, io);
    let backup = classify_tree_evidence(&paths.backup, &journal, inventory, io);
    let staging = classify_tree_evidence(&paths.staging, &journal, inventory, io);
    Ok(InspectedRepair {
        evidence: RepairEvidence {
            journal: RepairJournalEvidence::Valid,
            phase: journal.phase,
            target,
            backup,
            staging,
            manifest_valid,
            journal_temp_present,
            epoch: journal_epoch_evidence(epoch, &journal),
        },
        journal: Some(journal),
    })
}

/// TODO: Document validate_repair_journal.
fn validate_repair_journal(
    paths: &PublicationPaths,
    target: &PublicationTarget,
    transaction_id: &PublicationTransactionId,
    journal: &PublicationJournal,
) -> Result<()> {
    if &journal.target != target || &journal.transaction_id != transaction_id {
        return Err(invalid_publication("repair journal identity mismatch"));
    }
    let expected = relative_path_evidence(target, transaction_id);
    if journal.paths != expected {
        return Err(invalid_publication(
            "repair journal path evidence does not match canonical paths",
        ));
    }
    let canonical = PublicationPaths::new(
        paths
            .target
            .parent()
            .ok_or_else(|| invalid_publication("repair target has no parent"))?,
        target,
        transaction_id,
    );
    if &canonical != paths {
        return Err(invalid_publication(
            "repair canonical path derivation mismatch",
        ));
    }
    Ok(())
}

/// TODO: Document validate_manifest_layout.
fn validate_manifest_layout(
    journal: &PublicationArtifactManifest,
    resolved: &PublicationArtifactManifest,
) -> Result<()> {
    if journal.same_layout_as(resolved) {
        Ok(())
    } else {
        Err(invalid_publication(
            "repair artifact manifest layout mismatch",
        ))
    }
}

/// TODO: Document validate_manifest_artifacts.
fn validate_manifest_artifacts(
    paths: &PublicationPaths,
    journal: &PublicationJournal,
    resolved: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    for (persisted, resolved) in journal
        .artifact_manifest
        .entries
        .iter()
        .zip(&resolved.entries)
    {
        validate_manifest_artifact(paths, journal.phase, persisted, resolved, io)?;
    }
    Ok(())
}

/// TODO: Document validate_manifest_artifact.
fn validate_manifest_artifact(
    paths: &PublicationPaths,
    phase: PublicationPhase,
    persisted: &super::PublicationArtifactManifestEntry,
    resolved: &super::PublicationArtifactManifestEntry,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let (original_path, promoted_path) = resolved_artifact_paths(resolved);
    let original = observed_artifact_digest(&original_path, io)?;
    let promoted = if promoted_path == original_path {
        original.clone()
    } else {
        observed_artifact_digest(&promoted_path, io)?
    };
    let backup = observed_artifact_digest(&sidecar_backup_path(paths, resolved), io)?;
    let old = &persisted.original_digest;
    let new = &persisted.promoted_digest;
    let backup_valid = backup.is_none() || digests_match(&backup, old);
    let legal = if promoted_path == original_path {
        digests_match(&original, old) && backup_valid
    } else {
        match phase {
            PublicationPhase::Prepared => {
                ((digests_match(&original, old) && digests_match(&promoted, new))
                    || (original.is_none()
                        && digests_match(&promoted, new)
                        && digests_match(&backup, old))
                    || (original.is_none() && promoted.is_none() && digests_match(&backup, old))
                    || (digests_match(&original, new) && promoted.is_none())
                    || (digests_match(&original, old) && promoted.is_none()))
                    && backup_valid
            }
            PublicationPhase::Committed => {
                digests_match(&original, new) && promoted.is_none() && backup_valid
            }
            PublicationPhase::RolledBack => {
                digests_match(&original, old) && promoted.is_none() && backup_valid
            }
            PublicationPhase::Quarantined => true,
        }
    };
    if legal {
        Ok(())
    } else {
        Err(invalid_publication(format!(
            "repair artifact digest evidence mismatch for '{}'",
            persisted.original_relative_path.display()
        )))
    }
}

fn digests_match(observed: &Option<ContentDigest>, expected: &Option<ContentDigest>) -> bool {
    observed == expected
}

fn observed_artifact_digest(path: &Path, io: &PublicationIo<'_>) -> Result<Option<ContentDigest>> {
    if !path.exists() {
        return Ok(None);
    }
    reject_symlinked_managed_path(path, "publication repair sidecar")?;
    io.before_digest(path)?;
    artifact_digest(path).map(Some)
}

/// TODO: Document classify_tree_evidence.
fn classify_tree_evidence(
    path: &Path,
    journal: &PublicationJournal,
    inventory: &TantivyManagedInventory,
    io: &PublicationIo<'_>,
) -> RepairArtifactEvidence {
    if !path.exists() {
        return RepairArtifactEvidence::Missing;
    }
    if reject_symlinked_managed_path(path, "publication repair artifact").is_err() {
        return RepairArtifactEvidence::Unreadable;
    }
    if io.before_digest(path).is_err() {
        return RepairArtifactEvidence::Unreadable;
    }
    // A journal naming an unknown digest version (written by a newer binary)
    // cannot prove any tree is its old or new content: no digest is observed.
    let observed = match journal.tree_digest_version() {
        Some(version) => tenant_tree_digest(path, inventory, version).map(Some),
        None => Ok(None),
    };
    match observed {
        Ok(Some(digest)) if digest == journal.digest => {
            classify_digest_matching_new_tree(path, journal)
        }
        Ok(Some(digest)) if journal.prior_digest.as_ref() == Some(&digest) => {
            RepairArtifactEvidence::MatchesOld
        }
        // Ordered after both digest matches so a tree that is genuinely the old or
        // new content is never reclassified as a reservation.
        Ok(_) if journal.prior_digest.is_none() && tree_is_empty(path) => {
            RepairArtifactEvidence::Reservation
        }
        Ok(_) => RepairArtifactEvidence::Mismatch,
        Err(_) => RepairArtifactEvidence::Unreadable,
    }
}

fn classify_digest_matching_new_tree(
    path: &Path,
    journal: &PublicationJournal,
) -> RepairArtifactEvidence {
    let Some(fence) = journal.fence_evidence.as_ref() else {
        return RepairArtifactEvidence::MatchesNew;
    };
    match super::read_strict_committed_seq(path) {
        Ok(committed_seq) if committed_seq == fence.watermark().value() => {
            RepairArtifactEvidence::MatchesNew
        }
        Ok(_) => RepairArtifactEvidence::StrictWatermarkMismatch,
        Err(_) => RepairArtifactEvidence::Unreadable,
    }
}

fn tree_is_empty(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn classify_pre_journal_target(path: &Path, io: &PublicationIo<'_>) -> RepairArtifactEvidence {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => RepairArtifactEvidence::Unreadable,
        Ok(metadata) if metadata.is_dir() => {
            if reject_symlinked_managed_path(path, "publication repair artifact").is_err()
                || io.before_digest(path).is_err()
            {
                RepairArtifactEvidence::Unreadable
            } else {
                RepairArtifactEvidence::StructurallyProvenOld
            }
        }
        Ok(_) => RepairArtifactEvidence::Mismatch,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            RepairArtifactEvidence::Missing
        }
        Err(_) => RepairArtifactEvidence::Unreadable,
    }
}

fn classify_pre_journal_residue(path: &Path, io: &PublicationIo<'_>) -> RepairArtifactEvidence {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => RepairArtifactEvidence::Unreadable,
        Ok(metadata) if metadata.is_dir() => {
            if reject_symlinked_managed_path(path, "publication repair artifact").is_err()
                || io.before_digest(path).is_err()
            {
                RepairArtifactEvidence::Unreadable
            } else {
                RepairArtifactEvidence::Mismatch
            }
        }
        Ok(_) => RepairArtifactEvidence::Mismatch,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            RepairArtifactEvidence::Missing
        }
        Err(_) => RepairArtifactEvidence::Unreadable,
    }
}

/// TODO: Document complete_publication_repair.
fn complete_publication_repair(
    paths: &PublicationPaths,
    journal: Option<&PublicationJournal>,
    manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let journal = require_valid_journal(journal)?;
    if paths.staging.exists() {
        capture_journaled_sidecars(paths, manifest, io)?;
        // Runtime repair runs while the index is served: readers wait on the
        // load lock instead of seeing the live name empty between renames.
        with_live_name_held(&paths.target, || {
            if paths.target.exists() {
                rename_path(&paths.target, &paths.backup, io)?;
            }
            rename_path(&paths.staging, &paths.target, io)
        })?;
    }
    io.checkpoint(PublicationFaultPoint::AfterRepairTargetRename)?;
    promote_journaled_sidecars(manifest, io)?;
    let committed = journal.clone().apply(PublicationEvent::Commit)?;
    persist_journal(paths, &committed, JournalWritePhase::Commit, io)?;
    cleanup_repair_residue(paths, &journal_temp_path(paths), io)
}

/// TODO: Document rollback_publication_repair.
fn rollback_publication_repair(
    paths: &PublicationPaths,
    journal: Option<&PublicationJournal>,
    manifest: &PublicationArtifactManifest,
    io: &PublicationIo<'_>,
) -> Result<()> {
    let journal = require_valid_journal(journal)?;
    remove_path_if_exists(&paths.staging, io)?;
    if paths.backup.exists() {
        with_live_name_held(&paths.target, || {
            remove_path_if_exists(&paths.target, io)?;
            rename_path(&paths.backup, &paths.target, io)
        })?;
    } else if journal.prior_digest.is_none() {
        // No prior tree was ever digested, so anything still at the target belongs to
        // this rolled-back transaction — a create-only reservation. This mirrors the
        // executor's own rollback, which likewise removes the target it created.
        remove_path_if_exists(&paths.target, io)?;
    }
    io.checkpoint(PublicationFaultPoint::AfterRepairTargetRename)?;
    restore_journaled_sidecars(paths, manifest, io)?;
    let rolled_back = journal.clone().apply(PublicationEvent::Rollback)?;
    persist_journal(paths, &rolled_back, JournalWritePhase::Rollback, io)?;
    cleanup_repair_residue(paths, &journal_temp_path(paths), io)
}

fn cleanup_repair_residue(
    paths: &PublicationPaths,
    journal_temp: &Path,
    io: &PublicationIo<'_>,
) -> Result<()> {
    cleanup_publication_residue(paths, io)?;
    remove_path_if_exists(journal_temp, io)?;
    Ok(())
}

/// TODO: Document quarantine_repair_evidence.
fn quarantine_repair_evidence(
    paths: &PublicationPaths,
    journal_temp: &Path,
    journal: Option<&PublicationJournal>,
    io: &PublicationIo<'_>,
) -> Result<()> {
    io.create_dir_all(&paths.quarantine)?;
    io.checkpoint(PublicationFaultPoint::DuringQuarantine)?;
    if let Some(journal) =
        journal.and_then(|journal| journal.clone().apply(PublicationEvent::Quarantine).ok())
    {
        let quarantine_journal = paths.quarantine.join("journal.json");
        io.write_file(
            &quarantine_journal,
            &serde_json::to_vec_pretty(&journal.to_json_value())?,
        )?;
        io.sync_file(&quarantine_journal)?;
    } else if paths.journal.exists() {
        copy_path_durably(&paths.journal, &paths.quarantine.join("journal.json"), io)?;
    }
    copy_quarantine_path(&paths.staging, &paths.quarantine.join("staging"), io)?;
    copy_quarantine_path(&paths.backup, &paths.quarantine.join("backup"), io)?;
    copy_quarantine_path(journal_temp, &paths.quarantine.join("journal.json.tmp"), io)?;
    io.sync_dir(&paths.quarantine)?;
    Ok(())
}

fn copy_quarantine_path(from: &Path, to: &Path, io: &PublicationIo<'_>) -> Result<()> {
    if from.exists() {
        copy_path_durably(from, to, io)?;
    }
    Ok(())
}

fn require_valid_journal(journal: Option<&PublicationJournal>) -> Result<&PublicationJournal> {
    journal.ok_or_else(|| invalid_publication("repair decision requires a valid journal"))
}

fn journal_temp_path(paths: &PublicationPaths) -> PathBuf {
    paths.journal.with_extension("json.tmp")
}

fn pre_journal_epoch_evidence(
    epoch: PublicationEpochObservation,
    paths: &PublicationPaths,
) -> RepairEpochEvidence {
    if epoch.has_sidecar_residue() {
        // A retained lock alone is not generation evidence, but it is only safe
        // to classify the pre-journal window as legacy when the fully-written
        // temporary journal explicitly carries no fence. Missing, corrupt, or
        // fenced temporary evidence remains fail-closed.
        let legacy_unfenced_temp = std::fs::read_to_string(journal_temp_path(paths))
            .ok()
            .and_then(|raw| PublicationJournal::from_recovery_json(&raw).ok())
            .is_some_and(|journal| journal.fence_evidence.is_none());
        if !legacy_unfenced_temp {
            return RepairEpochEvidence::FencedMissing;
        }
    }
    match epoch.durable_epoch() {
        Some(epoch) if epoch.0 > 0 => RepairEpochEvidence::PreJournalAdvanced,
        _ => RepairEpochEvidence::UnfencedOrLegacy,
    }
}

fn journal_epoch_evidence(
    epoch: PublicationEpochObservation,
    journal: &PublicationJournal,
) -> RepairEpochEvidence {
    let Some(fence) = journal.fence_evidence.as_ref() else {
        return RepairEpochEvidence::UnfencedOrLegacy;
    };
    match epoch.durable_epoch() {
        Some(durable) if durable == fence.epoch_new() => RepairEpochEvidence::FencedMatch,
        Some(_) => RepairEpochEvidence::FencedMismatch,
        None => RepairEpochEvidence::FencedMissing,
    }
}

fn decide_pre_journal_missing(evidence: RepairEvidence) -> RepairDecision {
    if !evidence.manifest_valid {
        return RepairDecision::Quarantine;
    }
    if evidence.target != RepairArtifactEvidence::StructurallyProvenOld
        || evidence.backup != RepairArtifactEvidence::Missing
    {
        return RepairDecision::Quarantine;
    }
    if matches!(evidence.staging, RepairArtifactEvidence::Unreadable) {
        return RepairDecision::Quarantine;
    }
    if evidence.journal_temp_present || evidence.staging != RepairArtifactEvidence::Missing {
        RepairDecision::Cleanup
    } else {
        RepairDecision::None
    }
}

fn evidence_allows_quarantined_live_target(evidence: RepairEvidence) -> bool {
    matches!(evidence.epoch, RepairEpochEvidence::UnfencedOrLegacy)
        && matches!(
            evidence.target,
            RepairArtifactEvidence::MatchesOld | RepairArtifactEvidence::MatchesNew
        )
}

fn decide_prepared(evidence: RepairEvidence) -> RepairDecision {
    use RepairArtifactEvidence::{MatchesNew as New, MatchesOld as Old, Missing, Reservation};
    match (evidence.target, evidence.backup, evidence.staging) {
        (Old, Missing, New) | (Missing, Old, New) | (New, Old, Missing) => RepairDecision::Complete,
        (Missing, Old, Missing) | (Old, Missing, Missing) => RepairDecision::Rollback,
        // A create-only activation crashed while holding its reservation. Nothing was
        // committed and nothing existed before it, so the bounded action is to undo
        // the transaction: drop the uncommitted staging tree and hand the name back.
        // Completing instead would publish content no caller was ever acknowledged.
        (Reservation, Missing, New | Missing) => RepairDecision::Rollback,
        _ => RepairDecision::Quarantine,
    }
}

fn decide_committed(evidence: RepairEvidence) -> RepairDecision {
    use RepairArtifactEvidence::{MatchesNew as New, MatchesOld as Old, Mismatch, Missing};
    match (evidence.target, evidence.backup, evidence.staging) {
        (New | Mismatch, Missing, Missing) => RepairDecision::None,
        (New, Old, Missing) => RepairDecision::Cleanup,
        _ => RepairDecision::Quarantine,
    }
}

fn decide_rolled_back(evidence: RepairEvidence) -> RepairDecision {
    use RepairArtifactEvidence::{MatchesOld as Old, Mismatch, Missing};
    match (evidence.target, evidence.backup, evidence.staging) {
        (Old | Mismatch, Missing, Missing) | (Missing, Missing, Missing) => RepairDecision::None,
        (Old, Missing, _) | (Missing, Missing, _) => RepairDecision::Cleanup,
        _ => RepairDecision::Quarantine,
    }
}

fn is_untrusted_artifact(evidence: RepairArtifactEvidence) -> bool {
    matches!(
        evidence,
        RepairArtifactEvidence::StrictWatermarkMismatch
            | RepairArtifactEvidence::Unreadable
            | RepairArtifactEvidence::StructurallyProvenOld
    )
}
