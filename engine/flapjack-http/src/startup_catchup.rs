//! Stub summary for engine/flapjack-http/src/startup_catchup.rs.
use crate::handlers::internal::apply_ops_to_state;
use crate::handlers::AppState;
use flapjack::index::manager::publication::{
    PreStagedActivationStage, PreStagedPublication, PublicationJournal,
    PublicationTargetDisposition,
};
use flapjack::index::oplog::read_committed_seq;
use flapjack::index::snapshot::import_from_bytes;
use flapjack_replication::types::GetOpsResponse;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Legacy helper that triggers delayed startup catch-up in the background.
/// Production bootstrap now uses `run_pre_serve_catchup` before serving.
pub fn spawn_startup_catchup(state: Arc<AppState>) {
    tokio::spawn(async move {
        run_startup_catchup(state).await;
    });
}

/// Legacy delayed startup catch-up path. Public for testing.
pub async fn run_startup_catchup(state: Arc<AppState>) {
    if state.replication_manager.is_none() {
        return; // Standalone mode — nothing to do
    }
    let Ok(_mutation_permit) = state.global_mutation_fence.admit_mutation().await else {
        tracing::info!("release mutation fence is active; skipping startup catch-up");
        return;
    };
    delayed_catchup_from_peers(&state).await;
}

/// Sleep briefly then run best-effort catch-up from peers. Used by the legacy
/// delayed startup path so the server is already accepting requests before
/// catch-up traffic begins.
async fn delayed_catchup_from_peers(state: &AppState) {
    tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

    tracing::info!("[REPL-catchup] Starting startup catch-up from peers");
    run_lenient_catchup_round(state, "REPL-catchup", "delayed startup catch-up skipped").await;
    tracing::info!("[REPL-catchup] Startup catch-up complete");
}

/// Run one non-strict catch-up round and log failures as debug-only skips.
async fn run_lenient_catchup_round(state: &AppState, log_prefix: &str, skip_reason: &str) {
    if let Err(error) = catchup_all_tenants(state, log_prefix, false).await {
        tracing::debug!("[{}] {}: {}", log_prefix, skip_reason, error);
    }
}

/// TODO: Document run_pre_serve_catchup.
pub async fn run_pre_serve_catchup(state: &AppState) -> Result<(), String> {
    let has_peers = state
        .replication_manager
        .as_ref()
        .is_some_and(|manager| manager.peer_count() > 0);
    if !has_peers {
        return Ok(());
    }

    let timeout_secs: u64 = std::env::var("FLAPJACK_STARTUP_CATCHUP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let strict_bootstrap = startup_catchup_strict_bootstrap_enabled();
    let timeout = tokio::time::Duration::from_secs(timeout_secs);
    let deadline = tokio::time::Instant::now() + timeout;

    tracing::info!(
        "[REPL-catchup] Pre-serve catch-up starting (timeout={}s)",
        timeout_secs
    );
    if !strict_bootstrap {
        tracing::warn!(
            "[REPL-catchup] strict bootstrap disabled via FLAPJACK_STARTUP_CATCHUP_STRICT; node may start before all peers are reachable"
        );
    }

    execute_timed_catchup(state, timeout, timeout_secs, strict_bootstrap).await?;
    wait_for_write_queues(state, deadline, timeout_secs, strict_bootstrap).await
}

/// TODO: Document execute_timed_catchup.
async fn execute_timed_catchup(
    state: &AppState,
    timeout: tokio::time::Duration,
    timeout_secs: u64,
    strict_bootstrap: bool,
) -> Result<(), String> {
    let catchup_result = tokio::time::timeout(
        timeout,
        catchup_all_tenants(state, "REPL-catchup", strict_bootstrap),
    )
    .await;

    match catchup_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => strict_or_skip(
            strict_bootstrap,
            format!("Pre-serve catch-up failed: {}", error),
        ),
        Err(_) => strict_or_skip(
            strict_bootstrap,
            format!(
                "pre-serve catch-up timed out after {}s; refusing to serve stale data",
                timeout_secs
            ),
        ),
    }
}

/// If strict, logs at error level and returns `Err`; otherwise logs at warn
/// level and returns `Ok(())` so the caller can continue.
fn strict_or_skip(strict_bootstrap: bool, error: String) -> Result<(), String> {
    if strict_bootstrap {
        tracing::error!("[REPL-catchup] {}", error);
        Err(error)
    } else {
        tracing::warn!("[REPL-catchup] {} (non-strict, continuing)", error);
        Ok(())
    }
}

/// Wait for all write queues to commit enqueued catch-up ops before serving.
async fn wait_for_write_queues(
    state: &AppState,
    deadline: tokio::time::Instant,
    timeout_secs: u64,
    strict_bootstrap: bool,
) -> Result<(), String> {
    let remaining = remaining_pre_serve_budget(deadline);
    if state.manager.wait_for_pending_tasks(remaining).await {
        tracing::info!("[REPL-catchup] Pre-serve catch-up complete");
        Ok(())
    } else {
        handle_write_queue_timeout(strict_bootstrap, timeout_secs)
    }
}

fn remaining_pre_serve_budget(deadline: tokio::time::Instant) -> tokio::time::Duration {
    deadline
        .checked_duration_since(tokio::time::Instant::now())
        .unwrap_or(tokio::time::Duration::ZERO)
}

fn handle_write_queue_timeout(strict_bootstrap: bool, timeout_secs: u64) -> Result<(), String> {
    strict_or_skip(
        strict_bootstrap,
        format!(
            "write queues did not drain within {}s after pre-serve catch-up",
            timeout_secs
        ),
    )
}

fn startup_catchup_strict_bootstrap_enabled() -> bool {
    parse_strict_bootstrap_override(
        std::env::var("FLAPJACK_STARTUP_CATCHUP_STRICT")
            .ok()
            .as_deref(),
    )
}

fn parse_strict_bootstrap_override(raw_value: Option<&str>) -> bool {
    !matches!(
        raw_value
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0") | Some("false")
    )
}

/// Run one round of catch-up from peers for all local tenants.
/// This is the core anti-entropy sync logic used by both startup catch-up
/// and the periodic background task (P0).
/// Public for testing.
pub async fn run_periodic_catchup(state: Arc<AppState>) {
    if state.replication_manager.is_none() {
        return;
    }
    let Ok(_mutation_permit) = state.global_mutation_fence.admit_mutation().await else {
        tracing::debug!("release mutation fence is active; periodic catch-up skipped");
        return;
    };
    run_lenient_catchup_round(&state, "REPL-sync", "periodic catch-up skipped").await;
}

/// Spawn a background task that runs catch-up from peers on a timer.
/// This is the P0 fix for network partition recovery without restart.
/// Configurable via FLAPJACK_SYNC_INTERVAL_SECS (default 60).
pub fn spawn_periodic_sync(
    state: Arc<AppState>,
    interval_secs: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(interval_secs));
        // If a sync cycle runs longer than the interval, skip missed ticks
        // rather than bursting back-to-back syncs.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await; // skip first immediate tick

        loop {
            interval.tick().await;
            tracing::debug!("[REPL-sync] Periodic sync starting");
            run_periodic_catchup(Arc::clone(&state)).await;
        }
    })
}

/// Core catch-up logic shared by startup and periodic sync.
/// Iterates tenant IDs discovered locally and from peers, compares local oplog
/// sequence against peers, and pulls any missed ops.
async fn catchup_all_tenants(
    state: &AppState,
    log_prefix: &str,
    strict_bootstrap: bool,
) -> Result<(), String> {
    let repl_mgr = match &state.replication_manager {
        Some(r) => Arc::clone(r),
        None => return Ok(()),
    };
    if repl_mgr.peer_count() == 0 {
        return Ok(());
    }

    let mut tenant_ids: BTreeSet<String> =
        match crate::tenant_dirs::durable_tenant_dir_names(&state.manager) {
            Ok(ids) => ids.into_iter().collect(),
            Err(e) => {
                let error = format!("cannot read data dir for startup catch-up: {e}");
                if strict_bootstrap {
                    return Err(error);
                }
                tracing::warn!("[{}] {}", log_prefix, error);
                return Ok(());
            }
        };
    let peer_tenants = if strict_bootstrap {
        repl_mgr.discover_tenants_from_peers_strict().await?
    } else {
        repl_mgr.discover_tenants_from_peers().await
    };
    tenant_ids.extend(peer_tenants);

    for tenant_id in tenant_ids {
        if let Err(error) = validate_tenant_id(&tenant_id) {
            if strict_bootstrap {
                return Err(format!("[{}] {}", log_prefix, error));
            }
            tracing::warn!("[{}] skipping invalid tenant id: {}", log_prefix, error);
            continue;
        }
        repush_failed_peer_ranges(state, &repl_mgr, &tenant_id, log_prefix, strict_bootstrap)
            .await?;
        catchup_single_tenant(state, &repl_mgr, &tenant_id, log_prefix, strict_bootstrap).await?;
    }

    Ok(())
}

fn retention_gap_detected(local_seq: u64, response: &GetOpsResponse) -> bool {
    if local_seq == 0 {
        return fresh_node_retention_gap_detected(response);
    }

    response
        .oldest_retained_seq
        .is_some_and(|oldest_retained| local_seq < oldest_retained)
}

fn fresh_node_retention_gap_detected(response: &GetOpsResponse) -> bool {
    // A fresh node needs retained history starting at seq 1; otherwise only
    // a snapshot can provide the compacted prefix.
    if let Some(oldest_retained_seq) = response.oldest_retained_seq {
        return oldest_retained_seq > 1;
    }

    match response.ops.first().map(|op| op.seq) {
        Some(1) => false,
        Some(_) => true,
        None => response.current_seq > 0,
    }
}

/// Downloads a snapshot from a replication peer and installs it as the tenant's
/// data directory, used during startup catchup when the local tenant is missing or stale.
async fn restore_tenant_from_snapshot(
    state: &AppState,
    repl_mgr: &Arc<flapjack_replication::manager::ReplicationManager>,
    tenant_id: &str,
    log_prefix: &str,
) -> Result<(), String> {
    let snapshot_bytes = match repl_mgr.download_snapshot_from_peer(tenant_id).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(format!(
                "[{}] failed to download snapshot for tenant '{}': {}",
                log_prefix, tenant_id, error
            ));
        }
    };

    let snapshot_len = snapshot_bytes.len();
    if let Err((step, error)) =
        restore_snapshot_bytes(&state.manager, tenant_id, snapshot_bytes).await
    {
        return Err(format!(
            "[{}] failed to install snapshot for tenant '{}' at step '{}': {}",
            log_prefix,
            tenant_id,
            step.as_tag(),
            error
        ));
    }

    tracing::info!(
        "[{}] Restored tenant '{}' from peer snapshot ({} bytes)",
        log_prefix,
        tenant_id,
        snapshot_len
    );
    Ok(())
}

/// Stable, non-PII tag identifying which internal sub-step of `install_snapshot_bytes`
/// produced a failure. Surfaced as the `sub_step` field on sanitized 500 responses
/// so the failing branch is observable in logs/test output without leaking paths,
/// tenant ids, or raw error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotInstallStep {
    ValidateTenantId,
    ValidateManagedPath,
    CleanStaging,
    RecoverInterrupted,
    ImportExtract,
    ValidateSnapshotTenantContent,
    RenameTenantToBackup,
    RenameStagingToTenant,
}

const SNAPSHOT_INSTALL_STEPS: [SnapshotInstallStep; 8] = [
    SnapshotInstallStep::ValidateTenantId,
    SnapshotInstallStep::ValidateManagedPath,
    SnapshotInstallStep::CleanStaging,
    SnapshotInstallStep::RecoverInterrupted,
    SnapshotInstallStep::ImportExtract,
    SnapshotInstallStep::ValidateSnapshotTenantContent,
    SnapshotInstallStep::RenameTenantToBackup,
    SnapshotInstallStep::RenameStagingToTenant,
];

/// Returns every stable, non-PII snapshot install failure tag that can appear
/// in sanitized import/restore responses.
pub fn snapshot_install_step_tags() -> impl Iterator<Item = &'static str> {
    SNAPSHOT_INSTALL_STEPS
        .into_iter()
        .map(SnapshotInstallStep::as_tag)
}

impl SnapshotInstallStep {
    pub(crate) fn as_tag(self) -> &'static str {
        match self {
            SnapshotInstallStep::ValidateTenantId => "validate_tenant_id",
            SnapshotInstallStep::ValidateManagedPath => "validate_managed_path",
            SnapshotInstallStep::CleanStaging => "clean_staging",
            SnapshotInstallStep::RecoverInterrupted => "recover_interrupted",
            SnapshotInstallStep::ImportExtract => "import_extract",
            SnapshotInstallStep::ValidateSnapshotTenantContent => {
                "validate_snapshot_tenant_content"
            }
            SnapshotInstallStep::RenameTenantToBackup => "rename_tenant_to_backup",
            SnapshotInstallStep::RenameStagingToTenant => "rename_staging_to_tenant",
        }
    }
}

/// Atomically installs a compressed snapshot as a tenant's data directory: extracts
/// to a staging path, backs up the existing tenant dir, then renames staging into place.
///
/// Returns the failing `SnapshotInstallStep` tag alongside the underlying error
/// string so callers can surface a stable, non-leaking sub-step tag on the 500
/// response while logging the full error server-side. Stage 1 diagnosis
/// (`docs/reference/research/may31_pm_ha_snapshot_flake_diagnosis.md`) identified the
/// `RenameTenantToBackup` / `RenameStagingToTenant` branches as the
/// timing-dependent producers of the HA snapshot-restore-under-load flake on
/// Linux tmpfs; the other branches fail deterministically on bad data or
/// missing state. The renames at lines 325/336 use a bounded retry loop to
/// absorb transient `EBUSY`/`ENOTEMPTY` from concurrent `unload_tenant` /
/// lingering file handles.
#[cfg(test)]
pub(crate) fn install_snapshot_bytes(
    manager: &flapjack::IndexManager,
    tenant_id: &str,
    snapshot_bytes: &[u8],
) -> Result<(), (SnapshotInstallStep, String)> {
    let publication = stage_snapshot_bytes(manager, tenant_id, snapshot_bytes)?;
    activate_snapshot_publication(manager, tenant_id, publication).map(|_| ())
}

fn stage_snapshot_bytes(
    manager: &flapjack::IndexManager,
    tenant_id: &str,
    snapshot_bytes: &[u8],
) -> Result<PreStagedPublication, (SnapshotInstallStep, String)> {
    validate_tenant_id(tenant_id)
        .map_err(|error| (SnapshotInstallStep::ValidateTenantId, error))?;
    let repair = manager
        .repair_publication_target(tenant_id)
        .map_err(|error| (snapshot_repair_step(&error), error.to_string()))?;
    stage_snapshot_bytes_after_repair(manager, tenant_id, snapshot_bytes, repair)
}

fn stage_snapshot_bytes_after_repair(
    manager: &flapjack::IndexManager,
    tenant_id: &str,
    snapshot_bytes: &[u8],
    repair: flapjack::index::manager::publication::PublicationRepairReport,
) -> Result<PreStagedPublication, (SnapshotInstallStep, String)> {
    if !matches!(
        repair.disposition,
        PublicationTargetDisposition::Loadable | PublicationTargetDisposition::Vacant
    ) {
        return Err((
            SnapshotInstallStep::RecoverInterrupted,
            format!("publication repair did not prove tenant '{tenant_id}' safe for staging"),
        ));
    }

    let target = flapjack::index::manager::publication::PublicationTarget::new(tenant_id)
        .map_err(|error| (SnapshotInstallStep::ValidateTenantId, error.to_string()))?;
    let publication = if repair.disposition == PublicationTargetDisposition::Vacant {
        PreStagedPublication::prepare_for_vacant_target(&manager.base_path, target)
    } else {
        PreStagedPublication::prepare(&manager.base_path, target)
    }
    .map_err(|error| (SnapshotInstallStep::CleanStaging, error.to_string()))?;

    if let Err(error) = import_from_bytes(snapshot_bytes, &publication.paths().staging) {
        let _ = publication.abort();
        return Err((
            SnapshotInstallStep::ImportExtract,
            format!("import snapshot bytes into staging failed: {error}"),
        ));
    }

    if let Err(error) = validate_snapshot_tenant_content(&publication.paths().staging, tenant_id) {
        let _ = publication.abort();
        return Err((SnapshotInstallStep::ValidateSnapshotTenantContent, error));
    }
    Ok(publication)
}

fn activate_snapshot_publication(
    manager: &flapjack::IndexManager,
    tenant_id: &str,
    publication: PreStagedPublication,
) -> Result<PublicationJournal, (SnapshotInstallStep, String)> {
    // The destination writer is quiesced by `restore_snapshot_bytes` before this
    // synchronous install runs, so the drain is no longer masqueraded by an
    // `unload` here — the `snapshot_restore_publication` checkpoint is reached
    // only after that manager-owned merge-quiescent drain.
    #[cfg(any(debug_assertions, test))]
    flapjack::index::write_queue::record_writer_lifecycle_publication_checkpoint(
        tenant_id,
        "snapshot_restore_publication",
    );
    let activation = publication
        .activate()
        .map_err(|error| (snapshot_activation_step(error.stage()), error.to_string()));
    unload_for_snapshot_publication(manager, tenant_id)?;
    activation
}

/// Stage and validate a snapshot off the async runtime, quiesce its destination,
/// then activate the staged generation off the async runtime.
///
/// An existing destination is fenced before repair and staging because its live
/// writer must not race recovery. An absent destination is staged first so an
/// invalid archive cannot leave a lock-only publication namespace; it is always
/// fenced before activation, so a concurrent first write is drained before the
/// staged generation replaces the tree. This is the single async restore entry
/// point for HTTP import, S3 restore, and replication startup catchup.
pub(crate) async fn restore_snapshot_bytes(
    manager: &Arc<flapjack::IndexManager>,
    tenant_id: &str,
    snapshot_bytes: Vec<u8>,
) -> Result<(), (SnapshotInstallStep, String)> {
    #[cfg(test)]
    flapjack::index::write_queue::record_writer_lifecycle_publication_checkpoint(
        tenant_id,
        "snapshot_restore_entry",
    );
    let (quiesce, publication) =
        prepare_snapshot_restore(manager, tenant_id, snapshot_bytes).await?;

    let manager = Arc::clone(manager);
    let tenant = tenant_id.to_string();
    tokio::task::spawn_blocking(move || {
        // Keep the fence with the blocking work even if the async caller is canceled.
        let _quiesce = quiesce;
        let journal = activate_snapshot_publication(&manager, &tenant, publication)?;
        manager
            .adopt_snapshot_publication(&journal)
            .map_err(|error| (SnapshotInstallStep::RecoverInterrupted, error.to_string()))
    })
    .await
    .map_err(|join_error| {
        (
            SnapshotInstallStep::RenameStagingToTenant,
            join_error.to_string(),
        )
    })?
}

async fn prepare_snapshot_restore(
    manager: &Arc<flapjack::IndexManager>,
    tenant_id: &str,
    snapshot_bytes: Vec<u8>,
) -> Result<
    (
        flapjack::index::manager::TenantQuiesce,
        PreStagedPublication,
    ),
    (SnapshotInstallStep, String),
> {
    validate_tenant_id(tenant_id)
        .map_err(|error| (SnapshotInstallStep::ValidateTenantId, error))?;
    if manager.base_path.join(tenant_id).exists() {
        let (quiesce, repair) = manager
            .quiesce_and_repair_publication_target(tenant_id)
            .await
            .map_err(|error| (snapshot_repair_step(&error), error.to_string()))?;
        let publication = stage_snapshot_bytes_after_repair_off_runtime(
            manager,
            tenant_id,
            snapshot_bytes,
            repair,
        )
        .await?;
        return Ok((quiesce, publication));
    }

    let publication = stage_snapshot_bytes_off_runtime(manager, tenant_id, snapshot_bytes).await?;
    match quiesce_snapshot_destination(manager, tenant_id).await {
        Ok(quiesce) => Ok((quiesce, publication)),
        Err(error) => {
            abort_staged_snapshot(publication).await;
            Err(error)
        }
    }
}

async fn stage_snapshot_bytes_off_runtime(
    manager: &Arc<flapjack::IndexManager>,
    tenant_id: &str,
    snapshot_bytes: Vec<u8>,
) -> Result<PreStagedPublication, (SnapshotInstallStep, String)> {
    let manager = Arc::clone(manager);
    let tenant = tenant_id.to_string();
    tokio::task::spawn_blocking(move || stage_snapshot_bytes(&manager, &tenant, &snapshot_bytes))
        .await
        .map_err(|join_error| (SnapshotInstallStep::ImportExtract, join_error.to_string()))?
}

async fn stage_snapshot_bytes_after_repair_off_runtime(
    manager: &Arc<flapjack::IndexManager>,
    tenant_id: &str,
    snapshot_bytes: Vec<u8>,
    repair: flapjack::index::manager::publication::PublicationRepairReport,
) -> Result<PreStagedPublication, (SnapshotInstallStep, String)> {
    let manager = Arc::clone(manager);
    let tenant = tenant_id.to_string();
    tokio::task::spawn_blocking(move || {
        stage_snapshot_bytes_after_repair(&manager, &tenant, &snapshot_bytes, repair)
    })
    .await
    .map_err(|join_error| (SnapshotInstallStep::ImportExtract, join_error.to_string()))?
}

async fn quiesce_snapshot_destination(
    manager: &Arc<flapjack::IndexManager>,
    tenant_id: &str,
) -> Result<flapjack::index::manager::TenantQuiesce, (SnapshotInstallStep, String)> {
    manager
        .quiesce_tenant(&tenant_id.to_string())
        .await
        .map_err(|error| (SnapshotInstallStep::RecoverInterrupted, error.to_string()))
}

async fn abort_staged_snapshot(publication: PreStagedPublication) {
    match tokio::task::spawn_blocking(move || publication.abort()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::error!("snapshot staging cleanup failed: {error}"),
        Err(error) => tracing::error!("snapshot staging cleanup task failed: {error}"),
    }
}

fn snapshot_repair_step(error: &flapjack::FlapjackError) -> SnapshotInstallStep {
    if is_publication_staging_path_rejection(error) {
        SnapshotInstallStep::ValidateManagedPath
    } else {
        SnapshotInstallStep::RecoverInterrupted
    }
}

fn is_publication_staging_path_rejection(error: &flapjack::FlapjackError) -> bool {
    let message = match error {
        flapjack::FlapjackError::Io(message) | flapjack::FlapjackError::InvalidQuery(message) => {
            message.as_str()
        }
        _ => return false,
    };
    let managed_rejection = message.contains("refusing symlinked publication repair managed")
        || message.contains("refusing symlinked tenant inventory root");
    managed_rejection && (message.contains("/staging'") || message.contains("\\staging'"))
}

fn unload_for_snapshot_publication(
    manager: &flapjack::IndexManager,
    tenant_id: &str,
) -> Result<(), (SnapshotInstallStep, String)> {
    manager
        .unload(&tenant_id.to_string())
        .map_err(|error| (SnapshotInstallStep::RecoverInterrupted, error.to_string()))
}

fn snapshot_activation_step(stage: PreStagedActivationStage) -> SnapshotInstallStep {
    match stage {
        PreStagedActivationStage::BackupTarget => SnapshotInstallStep::RenameTenantToBackup,
        PreStagedActivationStage::Prepare | PreStagedActivationStage::PromoteStaging => {
            SnapshotInstallStep::RenameStagingToTenant
        }
    }
}
fn validate_tenant_id(tenant_id: &str) -> Result<(), String> {
    flapjack::validate_index_name(tenant_id)
        .map_err(|error| format!("invalid tenant id '{}': {}", tenant_id, error))
}

/// Reject staged snapshot content when its retained oplog entries belong to a
/// different tenant than the one currently being restored.
///
/// Replication catch-up already rejects foreign-tenant op payloads before they
/// are applied. Snapshot fallback must enforce the same invariant so a peer
/// cannot replace tenant A with a tarball exported from tenant B.
fn validate_snapshot_tenant_content(
    staging_path: &std::path::Path,
    expected_tenant_id: &str,
) -> Result<(), String> {
    let oplog_dir = staging_path.join("oplog");
    let oplog_metadata = std::fs::symlink_metadata(&oplog_dir).map_err(|error| {
        format!(
            "staged snapshot missing required oplog dir '{}': {}",
            oplog_dir.display(),
            error
        )
    })?;
    if oplog_metadata.file_type().is_symlink() {
        return Err(format!(
            "staged snapshot oplog path must not be a symlink: {}",
            oplog_dir.display()
        ));
    }
    if !oplog_metadata.is_dir() {
        return Err(format!(
            "staged snapshot oplog path must be a directory: {}",
            oplog_dir.display()
        ));
    }

    let oplog = flapjack::index::oplog::OpLog::open(
        &oplog_dir,
        expected_tenant_id,
        "snapshot_restore_validation",
    )
    .map_err(|error| {
        format!(
            "open staged snapshot oplog '{}' failed: {}",
            oplog_dir.display(),
            error
        )
    })?;

    if let Some(foreign_op) = oplog
        .read_since(0)
        .map_err(|error| {
            format!(
                "read staged snapshot oplog '{}' failed: {}",
                oplog_dir.display(),
                error
            )
        })?
        .into_iter()
        .find(|op| op.tenant_id != expected_tenant_id)
    {
        return Err(format!(
            "snapshot oplog entry seq {} belongs to tenant '{}' instead of '{}'",
            foreign_op.seq, foreign_op.tenant_id, expected_tenant_id
        ));
    }

    Ok(())
}
fn read_local_ops_since(
    state: &AppState,
    tenant_id: &str,
    since_seq: u64,
) -> Result<Vec<flapjack::index::oplog::OpLogEntry>, String> {
    let Some(oplog) = state.manager.get_oplog(tenant_id) else {
        return Ok(Vec::new());
    };
    oplog.read_since(since_seq).map_err(|error| {
        format!(
            "failed to read local oplog for tenant '{}' since seq {}: {}",
            tenant_id, since_seq, error
        )
    })
}

/// Retry pending local ops for peers that still show a recorded delivery error.
/// TODO: Document repush_failed_peer_ranges.
#[allow(clippy::cognitive_complexity)] // Per-peer retry/strict-mode handling is centralized here to keep startup catch-up failure semantics in one place.
async fn repush_failed_peer_ranges(
    state: &AppState,
    repl_mgr: &Arc<flapjack_replication::manager::ReplicationManager>,
    tenant_id: &str,
    log_prefix: &str,
    strict_bootstrap: bool,
) -> Result<(), String> {
    let Some(peer_cursors) = repl_mgr.get_peer_cursors(tenant_id) else {
        return Ok(());
    };

    for peer_cursor in peer_cursors.iter() {
        let peer_id = peer_cursor.key().clone();
        let cursor = peer_cursor.value().clone();
        if cursor.last_delivery_error.is_none() {
            continue;
        }

        let since_seq = cursor.last_acked_seq.unwrap_or(0);
        let pending_ops = match read_local_ops_since(state, tenant_id, since_seq) {
            Ok(ops) => ops,
            Err(error) => {
                if strict_bootstrap {
                    return Err(format!("[{}] {}", log_prefix, error));
                }
                tracing::warn!("[{}] {}", log_prefix, error);
                continue;
            }
        };
        if pending_ops.is_empty() {
            continue;
        }

        tracing::warn!(
            "[{}] re-pushing {} pending ops to failed peer {} for tenant '{}' from seq {}",
            log_prefix,
            pending_ops.len(),
            peer_id,
            tenant_id,
            since_seq
        );
        if let Err(error) = repl_mgr
            .replicate_ops_to_peer(tenant_id, &peer_id, pending_ops)
            .await
        {
            if strict_bootstrap {
                return Err(format!(
                    "[{}] failed to re-push pending ops for tenant '{}' to peer {}: {}",
                    log_prefix, tenant_id, peer_id, error
                ));
            }
            tracing::warn!(
                "[{}] failed to re-push pending ops for tenant '{}' to peer {}: {}",
                log_prefix,
                tenant_id,
                peer_id,
                error
            );
        }
    }

    Ok(())
}

/// Handle a fetch-ops failure: strict mode returns an error to abort catch-up,
/// lenient mode logs and returns `Ok(())` so the caller can skip this tenant.
fn handle_fetch_error(
    error: String,
    log_prefix: &str,
    tenant_id: &str,
    strict_bootstrap: bool,
) -> Result<(), String> {
    if strict_bootstrap {
        Err(format!(
            "[{}] failed to fetch missed ops for tenant '{}': {}",
            log_prefix, tenant_id, error
        ))
    } else {
        tracing::debug!(
            "[{}] Could not reach peer for '{}': {}",
            log_prefix,
            tenant_id,
            error
        );
        Ok(())
    }
}

/// Catches up a single tenant by fetching missed oplog entries from a replication
/// peer, falling back to full snapshot download if the peer's log has been truncated.
async fn catchup_single_tenant(
    state: &AppState,
    repl_mgr: &Arc<flapjack_replication::manager::ReplicationManager>,
    tenant_id: &str,
    log_prefix: &str,
    strict_bootstrap: bool,
) -> Result<(), String> {
    validate_tenant_id(tenant_id).map_err(|error| format!("[{}] {}", log_prefix, error))?;
    let tenant_path = state.manager.base_path.join(tenant_id);
    let local_seq = read_committed_seq(&tenant_path);
    let response = match fetch_missed_ops(repl_mgr, tenant_id, local_seq, strict_bootstrap).await {
        Ok(response) => response,
        Err(error) => {
            return handle_fetch_error(error, log_prefix, tenant_id, strict_bootstrap);
        }
    };

    if retention_gap_detected(local_seq, &response) {
        tracing::warn!(
            "[{}] Tenant '{}' is behind retained peer history (local_seq={}, peer_seq={}, oldest_retained_seq={:?}); restoring full snapshot",
            log_prefix,
            tenant_id,
            local_seq,
            response.current_seq,
            response.oldest_retained_seq
        );
        return restore_tenant_from_snapshot(state, repl_mgr, tenant_id, log_prefix).await;
    }

    if response.ops.is_empty() {
        tracing::debug!("[{}] Tenant '{}' is up-to-date", log_prefix, tenant_id);
        return Ok(());
    }

    tracing::info!(
        "[{}] {} missed ops for tenant '{}' (local_seq={})",
        log_prefix,
        response.ops.len(),
        tenant_id,
        local_seq
    );
    apply_and_log_ops(state, tenant_id, &response.ops, log_prefix).await
}

/// TODO: Document fetch_missed_ops.
async fn fetch_missed_ops(
    repl_mgr: &Arc<flapjack_replication::manager::ReplicationManager>,
    tenant_id: &str,
    local_seq: u64,
    strict_bootstrap: bool,
) -> Result<GetOpsResponse, String> {
    if strict_bootstrap {
        repl_mgr
            .catch_up_from_peer_with_metadata_strict(tenant_id, local_seq)
            .await
    } else {
        repl_mgr
            .catch_up_from_peer_with_metadata(tenant_id, local_seq)
            .await
    }
}

/// Applies a batch of oplog entries to a tenant via the index manager and logs
/// the resulting sequence number or error.
async fn apply_and_log_ops(
    state: &AppState,
    tenant_id: &str,
    ops: &[flapjack::index::oplog::OpLogEntry],
    log_prefix: &str,
) -> Result<(), String> {
    match apply_ops_to_state(state, tenant_id, ops).await {
        Ok(seq) => {
            tracing::info!(
                "[{}] Applied ops up to seq {} for tenant '{}'",
                log_prefix,
                seq,
                tenant_id
            );
            Ok(())
        }
        Err(error) => Err(format!(
            "[{}] failed to apply ops for '{}': {}",
            log_prefix, tenant_id, error
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        install_snapshot_bytes, parse_strict_bootstrap_override, prepare_snapshot_restore,
        restore_snapshot_bytes, retention_gap_detected,
    };
    use crate::handlers::AppState;
    use crate::test_helpers::{
        assert_quiescence_before_publication, quiesced_snapshot_bytes, snapshot_tree,
    };
    use axum::{extract::State, routing::get, routing::post, Json, Router};
    use flapjack::index::oplog::AppendDurability;
    use flapjack::index::snapshot::export_to_bytes;
    use flapjack_replication::config::{NodeConfig, PeerConfig};
    use flapjack_replication::manager::ReplicationManager;
    use flapjack_replication::types::GetOpsResponse;
    use flapjack_replication::types::ReplicateOpsRequest;
    use std::sync::{Arc, Mutex, OnceLock};
    use tempfile::TempDir;

    fn test_document(id: &str, title: &str) -> flapjack::types::Document {
        flapjack::types::Document::from_json(&serde_json::json!({
            "objectID": id,
            "title": title,
        }))
        .unwrap()
    }

    async fn snapshot_bytes_with_document(tenant_id: &str, id: &str, title: &str) -> Vec<u8> {
        let temp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(temp.path());
        manager.create_tenant(tenant_id).unwrap();
        manager
            .add_documents_sync(tenant_id, vec![test_document(id, title)])
            .await
            .unwrap();
        quiesced_snapshot_bytes(&manager, tenant_id).await
    }

    #[tokio::test]
    async fn absent_snapshot_destination_is_fenced_before_installation() {
        let tenant_id = "absent_restore_admission_fence";
        flapjack::index::write_queue::clear_writer_lifecycle_test_events_for_tenant(tenant_id);
        let source_tmp = TempDir::new().unwrap();
        let source_manager = flapjack::IndexManager::new(source_tmp.path());
        source_manager.create_tenant(tenant_id).unwrap();
        source_manager
            .add_documents_sync(
                tenant_id,
                vec![flapjack::types::Document::from_json(&serde_json::json!({
                    "objectID": "snapshot_doc",
                    "title": "snapshot generation"
                }))
                .unwrap()],
            )
            .await
            .unwrap();
        source_manager.graceful_shutdown().await;
        let snapshot_bytes = quiesced_snapshot_bytes(&source_manager, tenant_id).await;
        assert_quiescence_before_publication(tenant_id, "snapshot_export_read");

        let destination_tmp = TempDir::new().unwrap();
        let manager = Arc::new(flapjack::IndexManager::new(destination_tmp.path()));
        let (quiesce, publication) = prepare_snapshot_restore(&manager, tenant_id, snapshot_bytes)
            .await
            .expect("an absent destination should still acquire an admission fence");
        let target =
            flapjack::index::manager::publication::PublicationTarget::new(tenant_id).unwrap();

        assert!(
            flapjack::index::manager::publication::publication_admission_is_fenced(
                &manager.base_path,
                &target,
            ),
            "snapshot activation must fence a concurrent first write even when the tenant tree is initially absent"
        );
        publication.abort().unwrap();
        drop(quiesce);
    }

    fn assert_unjournaled_snapshot_transaction_removed(
        manager: &flapjack::IndexManager,
        tenant_id: &str,
    ) {
        let publication_root = manager.base_path.join(".publication").join(tenant_id);
        let retained_paths = if publication_root.exists() {
            std::fs::read_dir(&publication_root)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let epoch_paths =
            flapjack::index::manager::publication::publication_epoch_paths_for_target_path(
                &manager.base_path.join(tenant_id),
            );
        assert!(
            retained_paths
                .iter()
                .all(|path| path == &epoch_paths.epoch || path == &epoch_paths.lock),
            "failed validation must remove its unjournaled transaction and may retain only canonical durable epoch/lock evidence; retained: {retained_paths:?}"
        );
    }

    /// TODO: Document snapshot_activation_stages_preserve_stable_response_tags.
    #[test]
    fn snapshot_activation_stages_preserve_stable_response_tags() {
        use flapjack::index::manager::publication::PreStagedActivationStage;

        assert_eq!(
            super::snapshot_activation_step(PreStagedActivationStage::BackupTarget),
            super::SnapshotInstallStep::RenameTenantToBackup
        );
        assert_eq!(
            super::snapshot_activation_step(PreStagedActivationStage::PromoteStaging),
            super::SnapshotInstallStep::RenameStagingToTenant
        );
        assert_eq!(
            super::snapshot_activation_step(PreStagedActivationStage::Prepare),
            super::SnapshotInstallStep::RenameStagingToTenant
        );
    }
    use tokio::sync::oneshot;

    // Async-aware mutex so the guard can be held across the `.await` points in
    // these tests without tripping `clippy::await_holding_lock`. Serializes
    // process-global env-var access across the catchup tests.
    fn env_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    /// Non-strict pre-serve catchup must succeed even when peers are unreachable.
    /// Regression: execute_timed_catchup hard-coded strict_bootstrap=true, ignoring
    /// the FLAPJACK_STARTUP_CATCHUP_STRICT=0 env var.
    #[tokio::test]
    async fn pre_serve_catchup_succeeds_with_unreachable_peers_when_not_strict() {
        let _env_guard = env_lock().lock().await;
        // SAFETY: env vars are process-global; this test must not run in parallel
        // with other tests that read these vars.
        unsafe {
            std::env::set_var("FLAPJACK_STARTUP_CATCHUP_STRICT", "0");
            std::env::set_var("FLAPJACK_STARTUP_CATCHUP_TIMEOUT_SECS", "2");
        }

        let tmp = TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&tmp).build();

        let node_config = flapjack_replication::config::NodeConfig {
            node_id: "test-node".to_string(),
            bind_addr: "0.0.0.0:7700".to_string(),
            advertise_addr: None,
            bootstrap_peer: None,
            peers: vec![flapjack_replication::config::PeerConfig {
                node_id: "unreachable-peer".to_string(),
                addr: "http://127.0.0.1:19999".to_string(),
            }],
        };
        let repl_mgr = flapjack_replication::manager::ReplicationManager::new(
            node_config,
            None,
            tmp.path().to_path_buf(),
        );

        // Override replication_manager on the built state.
        let state = crate::handlers::AppState {
            replication_manager: Some(repl_mgr),
            ..state
        };

        let result = super::run_pre_serve_catchup(&state).await;

        unsafe {
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_STRICT");
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_TIMEOUT_SECS");
        }

        assert!(
            result.is_ok(),
            "non-strict pre-serve catchup with unreachable peers should succeed, got: {:?}",
            result
        );
    }

    /// TODO: Document pre_serve_catchup_fails_with_unreachable_peer_when_strict.
    #[tokio::test]
    async fn pre_serve_catchup_fails_with_unreachable_peer_when_strict() {
        let _env_guard = env_lock().lock().await;
        // SAFETY: env vars are process-global; this test synchronizes reads/writes
        // via `env_lock` and restores the strict-mode defaults explicitly.
        unsafe {
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_STRICT");
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_TIMEOUT_SECS");
        }

        /// TODO: Document spawn_tenant_listing_peer.
        async fn spawn_tenant_listing_peer(
            addr: std::net::SocketAddr,
            state: Arc<AppState>,
        ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
            let app = Router::new()
                .route(
                    "/internal/tenants",
                    get(crate::handlers::internal::list_tenants),
                )
                .with_state(state);

            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let handle = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });
            (shutdown_tx, handle)
        }

        let tmp = TempDir::new().unwrap();
        let peer_tmp = TempDir::new().unwrap();
        let peer_state = crate::test_helpers::TestStateBuilder::new(&peer_tmp).build_shared();

        let reserved_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = reserved_listener.local_addr().unwrap();
        drop(reserved_listener);

        let (shutdown_tx, server_handle) =
            spawn_tenant_listing_peer(peer_addr, Arc::clone(&peer_state)).await;

        let mut state = crate::test_helpers::TestStateBuilder::new(&tmp).build();
        state.replication_manager = Some(flapjack_replication::manager::ReplicationManager::new(
            NodeConfig {
                node_id: "test-node".to_string(),
                bind_addr: "127.0.0.1:0".to_string(),
                advertise_addr: None,
                bootstrap_peer: None,
                peers: vec![
                    PeerConfig {
                        node_id: "reachable-peer".to_string(),
                        addr: format!("http://{}", peer_addr),
                    },
                    PeerConfig {
                        node_id: "unreachable-peer".to_string(),
                        addr: "http://127.0.0.1:1".to_string(),
                    },
                ],
            },
            None,
            tmp.path().to_path_buf(),
        ));
        let state = crate::handlers::AppState { ..state };

        let result = super::run_pre_serve_catchup(&state).await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;

        assert!(
            result.as_ref().err().is_some_and(
                |error| error.contains("peer unreachable-peer tenant discovery failed")
            ),
            "strict pre-serve catchup must fail on partial peer coverage, got: {:?}",
            result
        );
    }

    /// Runs strict (default) pre-serve catch-up for a node whose data folder holds
    /// `local` (name, optional file) against one peer serving `/internal/tenants`
    /// and `/internal/ops` from a data folder holding only an empty `omega` folder.
    /// Returns the catch-up result, every URI the peer saw, and the node's listing.
    async fn strict_catchup_beside_abandoned_peer_folder(
        local: &[(&str, Option<&str>)],
    ) -> (Result<(), String>, Vec<String>, Vec<String>) {
        let _env_guard = env_lock().lock().await;
        // SAFETY: env access is serialized by `env_lock`; strict is the default.
        unsafe {
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_STRICT");
            std::env::remove_var("FLAPJACK_STARTUP_CATCHUP_TIMEOUT_SECS");
        }
        let peer_tmp = TempDir::new().unwrap();
        let peer_state = crate::test_helpers::TestStateBuilder::new(&peer_tmp).build_shared();
        std::fs::create_dir(peer_state.manager.base_path.join("omega")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorder = Arc::clone(&seen);
        let app = Router::new()
            .route(
                "/internal/tenants",
                get(crate::handlers::internal::list_tenants),
            )
            .route("/internal/ops", get(crate::handlers::internal::get_ops))
            .with_state(peer_state)
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    recorder.lock().unwrap().push(request.uri().to_string());
                    next.run(request)
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let tmp = TempDir::new().unwrap();
        let mut state = crate::test_helpers::TestStateBuilder::new(&tmp).build();
        for (name, file) in local {
            let folder = state.manager.base_path.join(name);
            std::fs::create_dir(&folder).unwrap();
            if let Some(file) = file {
                std::fs::write(folder.join(file), b"records").unwrap();
            }
        }
        state.replication_manager = Some(ReplicationManager::new(
            NodeConfig {
                node_id: "test-node".to_string(),
                bind_addr: "127.0.0.1:0".to_string(),
                advertise_addr: None,
                bootstrap_peer: None,
                peers: vec![PeerConfig {
                    node_id: "listing-peer".to_string(),
                    addr: format!("http://{peer_addr}"),
                }],
            },
            None,
            tmp.path().to_path_buf(),
        ));
        let result = super::run_pre_serve_catchup(&state).await;
        server.abort();
        let listing = crate::handlers::internal::list_tenants(State(Arc::new(state)))
            .await
            .ok()
            .expect("node lists its tenants")
            .0
            .tenants;
        let seen = seen.lock().unwrap().clone();
        (result, seen, listing)
    }

    /// A folder abandoned before its index existed (here or on the peer) is not a
    /// tenant: strict catch-up does not ask a peer for it, so the node starts, and
    /// `/internal/tenants` does not offer it to other nodes.
    #[tokio::test]
    async fn strict_catchup_starts_beside_abandoned_folders_and_does_not_list_them() {
        let (result, seen, listing) =
            strict_catchup_beside_abandoned_peer_folder(&[("zeta", None)]).await;
        assert_eq!(result, Ok(()), "peer saw {seen:?}");
        assert!(
            seen.iter()
                .all(|uri| !uri.contains("zeta") && !uri.contains("omega")),
            "catch-up asked the peer for an abandoned folder: {seen:?}"
        );
        assert!(listing.is_empty(), "node listed {listing:?}");
    }

    /// A folder with real content and no index is still a tenant: it is listed and
    /// strict catch-up still asks the peer for it, failing as it did before.
    #[tokio::test]
    async fn strict_catchup_still_asks_for_a_folder_with_real_content() {
        let (result, seen, listing) =
            strict_catchup_beside_abandoned_peer_folder(&[("yotta", Some("records.bin"))]).await;
        assert!(
            result.as_ref().is_err_and(|error| error.contains("yotta")),
            "got {result:?}"
        );
        assert!(
            seen.iter().any(|uri| uri.contains("tenant_id=yotta")),
            "{seen:?}"
        );
        assert_eq!(listing, vec!["yotta".to_string()]);
    }

    #[test]
    fn strict_bootstrap_override_defaults_true() {
        assert!(parse_strict_bootstrap_override(None));
    }

    #[test]
    fn strict_bootstrap_override_accepts_false_values() {
        assert!(!parse_strict_bootstrap_override(Some("0")));
        assert!(!parse_strict_bootstrap_override(Some("false")));
        assert!(!parse_strict_bootstrap_override(Some("FALSE")));
    }

    #[test]
    fn strict_bootstrap_override_keeps_true_for_other_values() {
        assert!(parse_strict_bootstrap_override(Some("1")));
        assert!(parse_strict_bootstrap_override(Some("true")));
        assert!(parse_strict_bootstrap_override(Some("unexpected")));
    }

    #[tokio::test(start_paused = true)]
    async fn remaining_pre_serve_budget_shrinks_with_elapsed_time() {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);

        tokio::time::advance(tokio::time::Duration::from_secs(11)).await;
        assert_eq!(
            super::remaining_pre_serve_budget(deadline),
            tokio::time::Duration::from_secs(19)
        );

        tokio::time::advance(tokio::time::Duration::from_secs(19)).await;
        assert_eq!(
            super::remaining_pre_serve_budget(deadline),
            tokio::time::Duration::ZERO
        );
    }

    #[test]
    fn write_queue_timeout_is_error_in_strict_mode() {
        let result = super::handle_write_queue_timeout(true, 7);
        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|error| error.contains("write queues did not drain within 7s")),
            "strict mode must fail on write-queue timeout, got: {:?}",
            result
        );
    }

    #[test]
    fn write_queue_timeout_is_ok_in_non_strict_mode() {
        let result = super::handle_write_queue_timeout(false, 7);
        assert!(
            result.is_ok(),
            "non-strict mode should continue on write-queue timeout, got: {:?}",
            result
        );
    }

    #[test]
    fn retention_gap_true_when_local_seq_before_oldest_retained() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 250,
            oldest_retained_seq: Some(200),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(retention_gap_detected(150, &response));
    }

    #[test]
    fn retention_gap_true_for_brand_new_replica_when_peer_truncated() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 250,
            oldest_retained_seq: Some(200),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(retention_gap_detected(0, &response));
    }

    #[test]
    fn retention_gap_false_for_brand_new_replica_when_peer_retains_first_op() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 25,
            oldest_retained_seq: Some(1),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(!retention_gap_detected(0, &response));
    }

    #[test]
    fn retention_gap_true_for_brand_new_replica_when_metadata_missing_and_peer_has_history() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 25,
            oldest_retained_seq: None,
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(retention_gap_detected(0, &response));
    }

    #[test]
    fn retention_gap_false_when_metadata_missing() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 25,
            oldest_retained_seq: None,
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(!retention_gap_detected(10, &response));
    }

    #[test]
    fn retention_gap_false_when_local_seq_equals_oldest_retained() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 200,
            oldest_retained_seq: Some(200),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        // local_seq == oldest_retained means we are exactly caught up
        // to the oldest retained entry — not a gap.
        assert!(!retention_gap_detected(200, &response));
    }

    #[test]
    fn retention_gap_false_when_local_seq_above_oldest_retained() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: Vec::new(),
            current_seq: 300,
            oldest_retained_seq: Some(200),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        // local_seq > oldest_retained means we are ahead of the
        // oldest retained entry — definitely not a gap.
        assert!(!retention_gap_detected(250, &response));
    }

    /// TODO: Document retention_gap_false_for_brand_new_replica_when_metadata_missing_but_first_op_is_present.
    #[test]
    fn retention_gap_false_for_brand_new_replica_when_metadata_missing_but_first_op_is_present() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: vec![flapjack::index::oplog::OpLogEntry {
                seq: 1,
                tenant_id: "t1".to_string(),
                node_id: "n1".to_string(),
                op_type: "upsert".to_string(),
                payload: serde_json::json!({"x": 1}),
                timestamp_ms: 0,
            }],
            current_seq: 25,
            oldest_retained_seq: None,
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(!retention_gap_detected(0, &response));
    }

    /// TODO: Document retention_gap_true_for_brand_new_replica_when_metadata_missing_and_first_op_is_truncated.
    #[test]
    fn retention_gap_true_for_brand_new_replica_when_metadata_missing_and_first_op_is_truncated() {
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: vec![flapjack::index::oplog::OpLogEntry {
                seq: 8,
                tenant_id: "t1".to_string(),
                node_id: "n1".to_string(),
                op_type: "upsert".to_string(),
                payload: serde_json::json!({"x": 1}),
                timestamp_ms: 0,
            }],
            current_seq: 25,
            oldest_retained_seq: None,
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        assert!(retention_gap_detected(0, &response));
    }
    /// TODO: Document retention_gap_true_even_when_ops_present.
    #[test]
    fn retention_gap_true_even_when_ops_present() {
        let dummy_op = flapjack::index::oplog::OpLogEntry {
            seq: 201,
            tenant_id: "t1".to_string(),
            node_id: "n1".to_string(),
            op_type: "upsert".to_string(),
            payload: serde_json::json!({"x": 1}),
            timestamp_ms: 0,
        };
        let response = GetOpsResponse {
            tenant_id: "t1".to_string(),
            ops: vec![dummy_op],
            current_seq: 300,
            oldest_retained_seq: Some(200),
            node_current_seqs: std::collections::BTreeMap::new(),
        };
        // Even when partial ops are returned (from oldest_retained
        // onwards), the gap is real — ops 151-199 are missing and a
        // full snapshot restore is needed.
        assert!(retention_gap_detected(150, &response));
    }
    /// TODO: Document install_snapshot_bytes_keeps_existing_tenant_on_invalid_snapshot.
    #[tokio::test]
    async fn install_snapshot_bytes_keeps_existing_tenant_on_invalid_snapshot() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "restore_target";
        manager.create_tenant(tenant_id).unwrap();
        assert!(manager.get_or_create_oplog(tenant_id).is_some());
        let facet_cache_key =
            flapjack::index::FacetCacheKey::new(tenant_id, "", "", vec!["facets".to_string()]);
        manager.facet_cache.insert(
            facet_cache_key.clone(),
            std::sync::Arc::new((
                std::time::Instant::now(),
                1,
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                true,
                1024, // Conservative weight for this small synthetic entry.
                true, // Exact cached counts.
            )),
        );
        let tenant_path = manager.base_path.join(tenant_id);
        std::fs::write(tenant_path.join("marker.txt"), "keep-me").unwrap();
        std::fs::create_dir_all(tenant_path.join("nested")).unwrap();
        std::fs::write(tenant_path.join("nested/keep.bin"), b"\x00keep\xff").unwrap();
        let live_before = snapshot_tree(&tenant_path);

        let result = install_snapshot_bytes(&manager, tenant_id, b"not-a-valid-snapshot");
        assert!(result.is_err(), "invalid snapshot import should fail");
        assert_eq!(
            snapshot_tree(&tenant_path),
            live_before,
            "existing tenant tree should remain byte-for-byte unchanged if snapshot import fails"
        );
        assert!(manager.loaded_tenant_ids().iter().any(|id| id == tenant_id));
        assert!(manager.get_oplog(tenant_id).is_some());
        assert!(manager.facet_cache.contains_key(&facet_cache_key));
        assert_unjournaled_snapshot_transaction_removed(&manager, tenant_id);
    }
    /// TODO: Document install_snapshot_bytes_replaces_existing_tenant_on_valid_snapshot.
    #[tokio::test]
    async fn install_snapshot_bytes_replaces_existing_tenant_on_valid_snapshot() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "restore_target";
        let tenant_path = manager.base_path.join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let old_marker = tenant_path.join("old.txt");
        std::fs::write(&old_marker, "old").unwrap();

        let snapshot_src = TempDir::new().unwrap();
        let new_marker_name = "new.txt";
        std::fs::write(snapshot_src.path().join(new_marker_name), "new").unwrap();
        let oplog = flapjack::index::oplog::OpLog::open(
            &snapshot_src.path().join("oplog"),
            tenant_id,
            "peer-node",
        )
        .unwrap();
        oplog
            .append(
                "upsert",
                serde_json::json!({"objectID": "doc-1", "body": {"_id": "doc-1", "title": "Restored"}}),
                AppendDurability::Buffered,
            )
            .unwrap();
        let snapshot_bytes = export_to_bytes(snapshot_src.path()).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, &snapshot_bytes);
        assert!(result.is_ok(), "valid snapshot install should succeed");
        assert!(
            !old_marker.exists(),
            "old tenant data should be replaced after successful snapshot install"
        );
        assert!(
            tenant_path.join(new_marker_name).exists(),
            "restored tenant should contain snapshot content"
        );
    }

    #[tokio::test]
    async fn restore_snapshot_bytes_creates_absent_tenant_from_valid_snapshot() {
        let tmp = TempDir::new().unwrap();
        let manager = Arc::new(flapjack::IndexManager::new(tmp.path()));
        let tenant_id = "restore_target";
        let tenant_path = manager.base_path.join(tenant_id);
        manager.create_tenant(tenant_id).unwrap();
        manager.delete_tenant(&tenant_id.to_string()).await.unwrap();
        assert!(
            !tenant_path.exists(),
            "fixture tenant must be absent after an explicit delete"
        );
        assert_eq!(
            manager
                .repair_publication_target(tenant_id)
                .unwrap()
                .disposition,
            flapjack::index::manager::publication::PublicationTargetDisposition::Vacant,
            "deletion must leave durable evidence that the target is safely vacant"
        );

        let snapshot_bytes = snapshot_bytes_with_document(tenant_id, "doc-1", "Restored").await;

        restore_snapshot_bytes(&manager, tenant_id, snapshot_bytes.clone())
            .await
            .expect("a valid snapshot must recreate an explicitly deleted tenant");
        let restored_document = manager
            .get_document(tenant_id, "doc-1")
            .unwrap()
            .expect("restored tenant must contain the snapshot document");
        assert_eq!(
            restored_document
                .fields
                .get("title")
                .and_then(|value| value.as_text()),
            Some("Restored"),
            "restored tenant must serve the snapshot generation"
        );

        manager.delete_tenant(&tenant_id.to_string()).await.unwrap();
        assert!(
            !tenant_path.exists(),
            "fixture tenant must be absent after deleting the restored generation"
        );
        assert_eq!(
            manager
                .repair_publication_target(tenant_id)
                .unwrap()
                .disposition,
            flapjack::index::manager::publication::PublicationTargetDisposition::Vacant,
            "deletion must retire the restored generation's committed journal"
        );

        restore_snapshot_bytes(&manager, tenant_id, snapshot_bytes)
            .await
            .expect("the same valid snapshot must survive a second delete-restore cycle");
        let restored_document = manager
            .get_document(tenant_id, "doc-1")
            .unwrap()
            .expect("restored tenant must contain the snapshot document after a second cycle");
        assert_eq!(
            restored_document
                .fields
                .get("title")
                .and_then(|value| value.as_text()),
            Some("Restored"),
            "second restore must serve the same snapshot generation"
        );
    }

    #[tokio::test]
    async fn rejected_first_snapshot_allows_valid_retry_on_absent_destination() {
        let tenant = "rejected_first_snapshot_retry";
        let foreign =
            snapshot_bytes_with_document("foreign_tenant", "foreign", "must not serve").await;
        let valid = snapshot_bytes_with_document(tenant, "valid", "retry generation").await;
        for (rejected, expected_step) in [
            (
                foreign,
                super::SnapshotInstallStep::ValidateSnapshotTenantContent,
            ),
            (
                b"not a compressed native snapshot".to_vec(),
                super::SnapshotInstallStep::ImportExtract,
            ),
        ] {
            let temp = TempDir::new().unwrap();
            let manager = flapjack::IndexManager::new(temp.path());
            let failure = restore_snapshot_bytes(&manager, tenant, rejected)
                .await
                .unwrap_err();
            assert_eq!(failure.0, expected_step);
            assert!(!temp.path().join(tenant).exists());
            assert_unjournaled_snapshot_transaction_removed(&manager, tenant);
            restore_snapshot_bytes(&manager, tenant, valid.clone())
                .await
                .expect("owned rejected staging must not poison a later valid snapshot");
            assert!(manager.get_document(tenant, "foreign").unwrap().is_none());
            assert_eq!(
                manager
                    .get_document(tenant, "valid")
                    .unwrap()
                    .unwrap()
                    .fields
                    .get("title")
                    .and_then(|value| value.as_text()),
                Some("retry generation")
            );
            manager.graceful_shutdown().await;
        }
    }

    #[tokio::test]
    async fn restore_snapshot_bytes_accepts_fenced_promotion_after_catchup_mutation() {
        use flapjack::index::manager::publication::{
            PreStagedPublication, PublicationPaths, PublicationPhase, PublicationRepairStatus,
            PublicationScanAction, PublicationTarget, PublicationTargetDisposition,
        };
        let tenant_id = "fenced_promotion_catchup_restore";
        let destination_tmp = TempDir::new().unwrap();
        let manager = Arc::new(flapjack::IndexManager::new(destination_tmp.path()));
        manager.create_tenant(tenant_id).unwrap();
        manager
            .add_documents_sync(
                tenant_id,
                vec![test_document("generation-a", "initial generation")],
            )
            .await
            .unwrap();

        let promoted_snapshot =
            snapshot_bytes_with_document(tenant_id, "generation-b", "promoted generation").await;
        let staging_baseline = manager
            .capture_replacement_staging_baseline(tenant_id)
            .await
            .unwrap();
        let target = PublicationTarget::new(tenant_id).unwrap();
        let publication =
            PreStagedPublication::prepare(&manager.base_path, target.clone()).unwrap();
        flapjack::index::snapshot::import_from_bytes(
            &promoted_snapshot,
            &publication.paths().staging,
        )
        .unwrap();
        manager
            .replace_index_contents_from_pre_staged(publication, tenant_id, staging_baseline)
            .await
            .unwrap();

        manager
            .add_documents_sync(
                tenant_id,
                vec![test_document("catchup", "forward catch-up")],
            )
            .await
            .unwrap();
        assert!(manager
            .get_document(tenant_id, "generation-b")
            .unwrap()
            .is_some());
        assert!(manager
            .get_document(tenant_id, "catchup")
            .unwrap()
            .is_some());

        let replacement_snapshot =
            snapshot_bytes_with_document(tenant_id, "generation-c", "replacement generation").await;
        let repair = manager.repair_publication_target(tenant_id).unwrap();
        let transaction = repair.transaction_id.clone().unwrap();
        let paths = PublicationPaths::new(&manager.base_path, &target, &transaction);
        let journal_exists_before_restore = paths.journal.exists();
        let adoption_exists_before_restore = paths
            .journal
            .with_file_name("runtime-adoption.json")
            .exists();
        let staging_exists_before_restore = paths.staging.exists();
        let backup_exists_before_restore = paths.backup.exists();
        let restore_result =
            restore_snapshot_bytes(&manager, tenant_id, replacement_snapshot).await;
        assert_eq!(repair.status, PublicationRepairStatus::Clean);
        assert_eq!(repair.action, PublicationScanAction::Clean);
        assert_eq!(repair.phase, Some(PublicationPhase::Committed));
        assert_eq!(
            repair.disposition,
            PublicationTargetDisposition::Loadable,
            "snapshot restore returned {restore_result:?}"
        );
        assert!(journal_exists_before_restore);
        assert!(adoption_exists_before_restore);
        assert!(!staging_exists_before_restore);
        assert!(!backup_exists_before_restore);
        restore_result
            .expect("adopted fenced publication must remain safe for snapshot replacement");
        assert!(manager
            .get_document(tenant_id, "generation-c")
            .unwrap()
            .is_some());
        assert!(manager
            .get_document(tenant_id, "generation-b")
            .unwrap()
            .is_none());
        assert!(manager
            .get_document(tenant_id, "catchup")
            .unwrap()
            .is_none());
    }

    /// TODO: Document install_snapshot_bytes_rejects_snapshot_without_oplog.
    #[tokio::test]
    async fn install_snapshot_bytes_rejects_snapshot_without_oplog() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "restore_target";
        let tenant_path = manager.base_path.join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        std::fs::write(tenant_path.join("keep.txt"), "keep-me").unwrap();
        std::fs::create_dir_all(tenant_path.join("nested")).unwrap();
        std::fs::write(tenant_path.join("nested/keep.bin"), b"\x00keep\xff").unwrap();
        let live_before = snapshot_tree(&tenant_path);

        let snapshot_src = TempDir::new().unwrap();
        std::fs::write(snapshot_src.path().join("new.txt"), "new").unwrap();
        let snapshot_bytes = export_to_bytes(snapshot_src.path()).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, &snapshot_bytes)
            .expect_err("snapshot without oplog must be rejected");
        assert_eq!(
            result.0,
            super::SnapshotInstallStep::ValidateSnapshotTenantContent,
            "missing oplog must fail before replacing existing tenant data"
        );
        assert!(
            result.1.contains("missing required oplog dir"),
            "error should identify the missing oplog proof, got: {}",
            result.1
        );
        assert_eq!(
            snapshot_tree(&tenant_path),
            live_before,
            "rejecting snapshots without tenant identity evidence must preserve existing tenant data"
        );
        assert_unjournaled_snapshot_transaction_removed(&manager, tenant_id);
    }

    /// TODO: Document install_snapshot_bytes_rejects_foreign_tenant_snapshot_oplog.
    #[tokio::test]
    async fn install_snapshot_bytes_rejects_foreign_tenant_snapshot_oplog() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "tenant_red";
        let tenant_path = manager.base_path.join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        std::fs::write(tenant_path.join("keep.txt"), "keep-me").unwrap();
        std::fs::create_dir_all(tenant_path.join("nested")).unwrap();
        std::fs::write(tenant_path.join("nested/keep.bin"), b"\x00keep\xff").unwrap();
        let live_before = snapshot_tree(&tenant_path);

        let snapshot_src = TempDir::new().unwrap();
        let foreign_tenant_id = "tenant_blue";
        let oplog_dir = snapshot_src.path().join("oplog");
        let oplog = flapjack::index::oplog::OpLog::open(&oplog_dir, foreign_tenant_id, "peer-node")
            .unwrap();
        oplog
            .append(
                "upsert",
                serde_json::json!({"objectID": "doc-1", "body": {"_id": "doc-1", "title": "Blue"}}),
                AppendDurability::Buffered,
            )
            .unwrap();
        let snapshot_bytes = export_to_bytes(snapshot_src.path()).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, &snapshot_bytes)
            .expect_err("foreign-tenant snapshot oplog must be rejected");
        assert_eq!(
            result.0,
            super::SnapshotInstallStep::ValidateSnapshotTenantContent,
            "foreign-tenant snapshot should fail before replacing existing tenant data"
        );
        assert!(
            result.1.contains("tenant_blue") && result.1.contains("tenant_red"),
            "error should identify both tenant ids, got: {}",
            result.1
        );
        assert_eq!(
            snapshot_tree(&tenant_path),
            live_before,
            "rejecting foreign snapshot content must preserve existing tenant data"
        );
        assert_unjournaled_snapshot_transaction_removed(&manager, tenant_id);
    }
    /// TODO: Document install_snapshot_bytes_restores_backup_before_retrying_failed_snapshot.
    #[tokio::test]
    async fn install_snapshot_bytes_restores_backup_before_retrying_failed_snapshot() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "restore_target";
        use flapjack::index::manager::publication::*;
        let target = PublicationTarget::new(tenant_id).unwrap();
        let transaction = PublicationTransactionId::new("interrupted").unwrap();
        let paths = PublicationPaths::new(&manager.base_path, &target, &transaction);
        let tenant_path = paths.target.clone();
        let backup_path = paths.backup.clone();
        std::fs::create_dir_all(&backup_path).unwrap();
        std::fs::write(backup_path.join("settings.json"), "keep-me").unwrap();
        let inventory = TantivyManagedInventory::new([]).unwrap();
        let prior_digest = canonical_tenant_tree_digest(&backup_path, &inventory).unwrap();
        let mut journal = PublicationJournal::prepare(
            transaction,
            target,
            PublicationGenerationEvidence::new("snapshot_generation").unwrap(),
            ContentDigest::new(format!("sha256:{}", "0".repeat(64))).unwrap(),
            paths.clone(),
        );
        journal.prior_digest = Some(prior_digest);
        std::fs::create_dir_all(paths.journal.parent().unwrap()).unwrap();
        std::fs::write(&paths.journal, journal.to_json_value().to_string()).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, b"not-a-valid-snapshot");
        assert!(result.is_err(), "invalid snapshot import should fail");
        assert!(
            tenant_path.join("settings.json").exists(),
            "retry should restore the interrupted backup before attempting a new snapshot install"
        );
        assert!(
            !backup_path.exists(),
            "restored backup should be moved back to the active tenant path"
        );
    }

    /// TODO: Document install_snapshot_bytes_rejects_path_traversal_tenant_id.
    #[tokio::test]
    async fn install_snapshot_bytes_rejects_path_traversal_tenant_id() {
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let victim = TempDir::new().unwrap();
        let victim_name = victim
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let marker = victim.path().join("marker.txt");
        std::fs::write(&marker, "keep-me").unwrap();

        let snapshot_src = TempDir::new().unwrap();
        std::fs::write(snapshot_src.path().join("new.txt"), "new").unwrap();
        let snapshot_bytes = export_to_bytes(snapshot_src.path()).unwrap();

        let malicious_tenant_id = format!("../{}", victim_name);
        let result = install_snapshot_bytes(&manager, &malicious_tenant_id, &snapshot_bytes);
        assert!(result.is_err(), "path traversal tenant id must be rejected");
        let (step, error_msg) = result.as_ref().expect_err("error tuple expected").clone();
        assert_eq!(
            step,
            super::SnapshotInstallStep::ValidateTenantId,
            "path traversal must fail at the validate_tenant_id step",
        );
        assert!(
            error_msg.contains("invalid tenant id"),
            "error should identify invalid tenant id, got: {:?}",
            error_msg
        );
        assert!(
            marker.exists(),
            "rejecting traversal tenant id must not modify sibling paths"
        );
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "keep-me",
            "victim marker content must remain unchanged"
        );
    }

    /// TODO: Document install_snapshot_bytes_rejects_symlinked_backup_path.
    #[cfg(unix)]
    #[tokio::test]
    async fn install_snapshot_bytes_rejects_symlinked_backup_path() {
        use flapjack::index::manager::publication::{
            PublicationPaths, PublicationTarget, PublicationTransactionId,
        };
        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let tenant_id = "tenant_safe";
        let backup_path = PublicationPaths::new(
            &manager.base_path,
            &PublicationTarget::new(tenant_id).unwrap(),
            &PublicationTransactionId::new("symlinked_backup").unwrap(),
        )
        .backup;
        std::fs::create_dir_all(backup_path.parent().unwrap()).unwrap();
        let victim = TempDir::new().unwrap();
        let marker = victim.path().join("marker.txt");
        std::fs::write(&marker, "keep-me").unwrap();
        std::os::unix::fs::symlink(victim.path(), &backup_path).unwrap();

        let snapshot_src = TempDir::new().unwrap();
        std::fs::write(snapshot_src.path().join("new.txt"), "new").unwrap();
        let snapshot_bytes = export_to_bytes(snapshot_src.path()).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, &snapshot_bytes);
        let (step, error_msg) = result.expect_err("symlinked backup path must be rejected");
        assert_eq!(
            step,
            super::SnapshotInstallStep::RecoverInterrupted,
            "backup symlink must fail during interrupted-restore recovery"
        );
        assert!(
            error_msg.contains("symlink"),
            "error should mention symlink rejection, got: {error_msg}"
        );
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "keep-me",
            "rejecting backup symlink must not modify external directories"
        );
        assert!(
            std::fs::symlink_metadata(&backup_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "rejected backup path should remain the original symlink for operator cleanup"
        );
    }

    /// TODO: Document install_snapshot_bytes_rejects_symlinked_staging_path.
    #[cfg(unix)]
    #[tokio::test]
    async fn install_snapshot_bytes_rejects_symlinked_staging_path() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let manager = flapjack::IndexManager::new(tmp.path());
        let outside = TempDir::new().unwrap();
        let outside_marker = outside.path().join("marker.txt");
        std::fs::write(&outside_marker, "keep-me").unwrap();

        use flapjack::index::manager::publication::{
            PublicationPaths, PublicationTarget, PublicationTransactionId,
        };
        let tenant_id = "restore_target";
        let staging_path = PublicationPaths::new(
            &manager.base_path,
            &PublicationTarget::new(tenant_id).unwrap(),
            &PublicationTransactionId::new("symlinked_staging").unwrap(),
        )
        .staging;
        std::fs::create_dir_all(staging_path.parent().unwrap()).unwrap();
        symlink(outside.path(), &staging_path).unwrap();

        let result = install_snapshot_bytes(&manager, tenant_id, b"not-a-valid-snapshot");
        assert!(result.is_err(), "symlinked staging path must be rejected");
        let (step, error_msg) = result.as_ref().expect_err("error tuple expected");
        assert_eq!(
            *step,
            super::SnapshotInstallStep::ValidateManagedPath,
            "caller-managed staging path rejection must keep the stable managed-path step"
        );
        assert!(
            error_msg.contains("symlink"),
            "error should mention symlink rejection, got: {error_msg:?}"
        );
        assert!(
            outside_marker.exists(),
            "rejecting the symlinked staging path must not modify the symlink target"
        );
        assert_eq!(
            std::fs::read_to_string(outside_marker).unwrap(),
            "keep-me",
            "symlink target content must remain unchanged"
        );
    }

    /// Periodic catch-up must proactively re-push only the missing seq range for peers
    /// left in `PeerCursor::Failed` state, before running the pull round.
    #[tokio::test]
    async fn periodic_catchup_repushes_failed_peer_missing_range_before_pull_round() {
        /// TODO: Document spawn_internal_server_on.
        async fn spawn_internal_server_on(
            addr: std::net::SocketAddr,
            state: Arc<AppState>,
            captured_batches: Arc<Mutex<Vec<Vec<u64>>>>,
        ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
            let app = Router::new()
                .route(
                    "/internal/replicate",
                    post(
                        move |State(state): State<Arc<AppState>>,
                              Json(req): Json<ReplicateOpsRequest>| {
                            let captured = Arc::clone(&captured_batches);
                            async move {
                                captured
                                    .lock()
                                    .unwrap()
                                    .push(req.ops.iter().map(|entry| entry.seq).collect());
                                crate::handlers::internal::replicate_ops(State(state), Json(req))
                                    .await
                            }
                        },
                    ),
                )
                .route("/internal/ops", get(crate::handlers::internal::get_ops))
                .route(
                    "/internal/tenants",
                    get(crate::handlers::internal::list_tenants),
                )
                .with_state(state);

            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let handle = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });
            (shutdown_tx, handle)
        }

        /// TODO: Document wait_for_cursor.
        async fn wait_for_cursor<F>(manager: &ReplicationManager, tenant_id: &str, check: F) -> bool
        where
            F: Fn(&flapjack_replication::manager::PeerCursor) -> bool,
        {
            for _ in 0..300 {
                if manager
                    .get_peer_cursors(tenant_id)
                    .as_ref()
                    .and_then(|tenant| tenant.get("peer-b").map(|entry| entry.clone()))
                    .is_some_and(|cursor| check(&cursor))
                {
                    return true;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            }
            false
        }

        let tmp_local = TempDir::new().unwrap();
        let tmp_peer = TempDir::new().unwrap();
        let local_state = crate::test_helpers::TestStateBuilder::new(&tmp_local).build();
        let peer_state = crate::test_helpers::TestStateBuilder::new(&tmp_peer).build_shared();
        let peer_capture = Arc::new(Mutex::new(Vec::<Vec<u64>>::new()));

        local_state.manager.create_tenant("tenant-red").unwrap();
        let local_oplog = local_state
            .manager
            .get_or_create_oplog("tenant-red")
            .unwrap();
        local_oplog
            .append(
                "upsert",
                serde_json::json!({"objectID": "doc-1", "body": {"_id": "doc-1", "title": "Alpha"}}),
                AppendDurability::Buffered,
            )
            .unwrap();
        local_oplog
            .append(
                "upsert",
                serde_json::json!({"objectID": "doc-2", "body": {"_id": "doc-2", "title": "Beta"}}),
                AppendDurability::Buffered,
            )
            .unwrap();
        let local_ops = local_oplog.read_since(0).unwrap();
        assert_eq!(local_ops.len(), 2);

        let reserved_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = reserved_listener.local_addr().unwrap();
        drop(reserved_listener);

        let repl_mgr = ReplicationManager::new(
            NodeConfig {
                node_id: "node-a".to_string(),
                bind_addr: "127.0.0.1:0".to_string(),
                advertise_addr: None,
                bootstrap_peer: None,
                peers: vec![PeerConfig {
                    node_id: "peer-b".to_string(),
                    addr: format!("http://{}", peer_addr),
                }],
            },
            None,
            tmp_local.path().to_path_buf(),
        );

        let local_state = Arc::new(AppState {
            replication_manager: Some(Arc::clone(&repl_mgr)),
            ..local_state
        });

        let (shutdown_tx, server_handle) = spawn_internal_server_on(
            peer_addr,
            Arc::clone(&peer_state),
            Arc::clone(&peer_capture),
        )
        .await;
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        repl_mgr
            .replicate_ops("tenant-red", vec![local_ops[0].clone()])
            .await;
        assert!(
            wait_for_cursor(&repl_mgr, "tenant-red", |cursor| {
                cursor.last_acked_seq == Some(1) && cursor.last_delivery_error.is_none()
            })
            .await,
            "initial push should ack seq 1"
        );

        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        peer_capture.lock().unwrap().clear();

        repl_mgr
            .replicate_ops("tenant-red", vec![local_ops[1].clone()])
            .await;
        assert!(
            wait_for_cursor(&repl_mgr, "tenant-red", |cursor| {
                cursor
                    .last_delivery_error
                    .as_ref()
                    .is_some_and(|error| !error.is_empty())
            })
            .await,
            "second push should move cursor to failed state"
        );

        let (shutdown_tx, server_handle) = spawn_internal_server_on(
            peer_addr,
            Arc::clone(&peer_state),
            Arc::clone(&peer_capture),
        )
        .await;
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        super::run_periodic_catchup(Arc::clone(&local_state)).await;

        for _ in 0..200 {
            if peer_state
                .manager
                .search("tenant-red", "Beta", None, None, 10)
                .map(|result| result.total == 1)
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }

        let replayed = peer_capture.lock().unwrap().clone();
        let last_batch = replayed.last().cloned().unwrap_or_default();
        assert_eq!(
            last_batch,
            vec![2],
            "periodic proactive re-push must replay only the missing range before pull catch-up"
        );

        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}
