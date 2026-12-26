//! Startup restore and snapshot boundaries for the opt-in document S3 log.
use flapjack::error::{FlapjackError, Result};
use flapjack::index::ha_log::{
    save_recovered_position, sha256_file, Cursor, HaIndexContext, HaIndexWorkGuard, HaLog,
    HaLogConfig, Leadership, NextLogObject, SnapshotNote, SNAPSHOT_FILE,
};
use flapjack::IndexManager;
use std::sync::Arc;
use tracing::Instrument;

/// Supported mutations enter the ordered HA log. Permanently unsupported
/// shapes receive the fixed refusal; POST searches retain the read policy.
pub(crate) async fn scope_guard(
    axum::extract::State(state): axum::extract::State<Arc<crate::handlers::AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;
    if state.manager.ha_log().is_none()
        || matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        )
        || matches!(
            crate::auth::route_policy(request.method(), request.uri().path()).effect,
            crate::auth::RouteEffect::Read | crate::auth::RouteEffect::FenceControl
        )
    {
        return next.run(request).await;
    }
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let route = route.as_str();
    if request.method() == Method::POST && route == "/internal/user-token-deletion" {
        return next.run(request).await;
    }
    let allowed = matches!(
        (request.method().as_str(), route),
        (
            "POST",
            "/1/indexes/:indexName"
                | "/1/indexes/:indexName/batch"
                | "/1/indexes/:indexName/snapshot"
                | "/1/indexes/:indexName/operation"
                | "/internal/ha/promote"
                | "/internal/ha/indexes"
                | "/internal/ha/replace"
                | "/internal/ha/replace/start"
                | "/internal/ha/settle/:index"
        ) | ("PUT" | "DELETE", "/1/indexes/:indexName/:objectID")
            | ("POST" | "PUT", "/1/indexes/:indexName/:objectID/partial")
            | (
                "POST",
                "/1/indexes/:indexName/clear" | "/1/indexes/:indexName/deleteByQuery"
            )
            | ("DELETE", "/internal/ha/indexes")
            | ("PUT", "/internal/application-configuration")
            | ("POST" | "PUT", "/1/indexes/:indexName/settings")
            | (
                "PUT" | "DELETE",
                "/1/indexes/:indexName/rules/:objectID"
                    | "/1/indexes/:indexName/synonyms/:objectID"
            )
            | (
                "POST",
                "/1/indexes/:indexName/rules/batch"
                    | "/1/indexes/:indexName/rules/clear"
                    | "/1/indexes/:indexName/synonyms/batch"
                    | "/1/indexes/:indexName/synonyms/clear"
                    | "/1/indexes/:indexName/rules/search"
                    | "/1/indexes/:indexName/synonyms/search"
            )
    );
    if allowed {
        let request = if route == "/1/indexes/:indexName/settings" {
            match settings_payload_guard(request).await {
                Ok(request) => request,
                Err(response) => return response,
            }
        } else {
            request
        };
        if !matches!(
            route,
            "/1/indexes/:indexName/snapshot"
                | "/1/indexes/:indexName/operation"
                | "/internal/ha/promote"
                | "/internal/ha/replace/start"
                | "/internal/ha/settle/:index"
                | "/internal/ha/indexes"
                | "/internal/application-configuration"
                | "/1/indexes/:indexName/settings"
                | "/1/indexes/:indexName/rules/search"
                | "/1/indexes/:indexName/synonyms/search"
        ) {
            let log = state.manager.ha_log().unwrap();
            return match log.document_request(next.run(request)).await {
                Ok(response) => response,
                Err(_) => {
                    let mut response = crate::error_response::json_error(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "HA write confirmation deadline expired",
                    );
                    response.headers_mut().insert(
                        "x-flapjack-write-ambiguous",
                        axum::http::HeaderValue::from_static("true"),
                    );
                    response
                }
            };
        }
        return next.run(request).await;
    }
    axum::response::IntoResponse::into_response(fixed_refusal())
}

fn invalid(message: impl Into<String>) -> FlapjackError {
    FlapjackError::S3(format!("HA restore: {}", message.into()))
}

/// Check write eligibility before a handler creates or loads a tenant. Generic
/// manager reopening remains usable for reads and maintenance outside this map.
pub(crate) fn admit_document_index(manager: &IndexManager, tenant: &str) -> Result<()> {
    check_document_index(manager, tenant)
        .map_err(|error| FlapjackError::WriteNotAdmitted(Box::new(error)))
}

/// Recheck eligibility without claiming the request has no task. Background
/// settings work already owns its client task when it reaches this boundary.
pub(crate) fn check_document_index(manager: &IndexManager, tenant: &str) -> Result<()> {
    if let Some(log) = manager.ha_log() {
        // A known held generation must refuse before interpreting its damaged
        // settings as a permanent client error. Healthy copies still take the
        // same replica and policy checks below.
        if log.contains_index(tenant) {
            log.admit(tenant).map_err(|error| match error {
                FlapjackError::WriteAckTimeout => FlapjackError::IndexPaused(tenant.to_owned()),
                other => other,
            })?;
        }
        if manager.ha_replica_primary(tenant)?.is_some() {
            return Err(FlapjackError::InvalidQuery(
                "HA replicas are read-only; write to the primary index".into(),
            ));
        }
        if !log.contains_index(tenant) {
            return Err(FlapjackError::Forbidden(
                "HA writes are not configured for this index".into(),
            ));
        }
        // A previous failed worker may have left durable admission for startup
        // replay. Its synchronous writer acquisition can fail before a task is
        // allocated, so apply the same HA retry contract at this boundary.
        manager.get_or_load(tenant).map_err(|error| match error {
            FlapjackError::Tantivy(ref message)
                if message.contains("Failed to acquire Lockfile: LockBusy") =>
            {
                FlapjackError::IndexPaused(tenant.to_owned())
            }
            other => other,
        })?;
    }
    Ok(())
}

mod startup;
pub(crate) use startup::{prepare_startup_families, reject_pending_settings};

/// Publish only completely restored trees. A crash during replay leaves the
/// live index absent, so restart repeats recovery rather than uploading a
/// partly replayed local oplog as if it were new primary writes.
pub(crate) async fn restore_empty_indexes(
    manager: &Arc<IndexManager>,
    config: &mut HaLogConfig,
) -> Result<()> {
    for (tenant, identity) in config.identities.clone() {
        let index_config = config.startup_index_config(&tenant)?;
        let restored = async {
            flapjack::index::ha_log::quarantine_marked_indexes(&manager.base_path, &index_config)?;
            restore_one_index(manager, &index_config, &tenant, &identity, None).await
        }
        .await;
        match restored {
            Err(error) if error.is_ha_storage_unavailable() => return Err(error),
            Err(error) => config.hold_startup_index(&tenant, error),
            Ok(()) => (),
        }
    }
    Ok(())
}

pub(crate) async fn restore_registered_index(
    manager: &Arc<IndexManager>,
    log: &HaLog,
    context: &HaIndexContext,
    pin: HaIndexWorkGuard,
) -> Result<()> {
    context.check_current(log)?;
    let registration = context.registration();
    restore_one_index(
        manager,
        context.config(),
        &registration.tenant_id,
        &registration.identity,
        Some((log, context, pin)),
    )
    .await?;
    manager.reconcile_ha_replica_views(&registration.tenant_id)
}

async fn restore_one_index(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    generation: Option<(&HaLog, &HaIndexContext, HaIndexWorkGuard)>,
) -> Result<()> {
    for attempt in 0..3 {
        match restore_one_attempt(manager, config, tenant, identity, generation.clone()).await {
            Err(FlapjackError::HaSnapshotReadUnavailable {
                cause:
                    flapjack::error::SnapshotReadFailure::MissingNote
                    | flapjack::error::SnapshotReadFailure::MissingArchive
                    | flapjack::error::SnapshotReadFailure::InterruptedBody,
                ..
            }) if attempt < 2 => {
                tracing::warn!(
                    tenant,
                    attempt,
                    "snapshot read failed during restore; selecting newest note again"
                );
            }
            result => return result,
        }
    }
    unreachable!()
}

async fn restore_one_attempt(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    generation: Option<(&HaLog, &HaIndexContext, HaIndexWorkGuard)>,
) -> Result<()> {
    if manager.base_path.join(tenant).exists() {
        return Ok(());
    }
    let restore_started = std::time::Instant::now();
    let staging = tempfile::Builder::new()
        .prefix(".tmp-ha-restore-")
        .tempdir_in(&manager.base_path)?;
    let staging = Arc::new(staging);
    let staged = IndexManager::new(staging.path());
    let mut cursor = Cursor::default();
    let mut leadership = Leadership::default();
    let download_started = std::time::Instant::now();
    let snapshot_download_ms;
    let snapshot_install_ms;
    let mut snapshot_bytes = 0;
    if let Some(key) = config.snapshot_notes(identity).await?.last() {
        let bytes =
            config
                .get(key)
                .await?
                .ok_or_else(|| FlapjackError::HaSnapshotReadUnavailable {
                    cause: flapjack::error::SnapshotReadFailure::MissingNote,
                    message: "listed snapshot note disappeared".into(),
                })?;
        let note: SnapshotNote = serde_json::from_slice(&bytes)?;
        if note.format != 1
            || note.tenant_id != tenant
            || note.index_identity != identity
            || note.floor > note.cursor.slot
            || (note.promotion_number > 0 && note.writer_id.is_empty())
            || !note
                .snapshot_key
                .starts_with(&format!("snapshots/{identity}/"))
            || !note.snapshot_key.ends_with(".tar.gz")
        {
            return Err(invalid("invalid snapshot note identity or floor"));
        }
        let archive = tempfile::Builder::new()
            .prefix(".tmp-ha-download-")
            .tempfile_in(&manager.base_path)?;
        let (downloaded_bytes, digest) = config
            .download_file_hashed(&note.snapshot_key, archive.path())
            .await?;
        snapshot_bytes = downloaded_bytes as usize;
        if digest != note.snapshot_sha256 {
            return Err(invalid("snapshot digest mismatch"));
        }
        snapshot_download_ms = download_started.elapsed().as_secs_f64() * 1000.0;
        let install_started = std::time::Instant::now();
        let destination = staging.path().join(tenant);
        let owner = Arc::clone(&staging);
        let pin = generation.as_ref().map(|(_, _, pin)| pin.clone());
        tokio::task::spawn_blocking(move || {
            let _owner = owner;
            let _pin = pin;
            flapjack::index::snapshot::import_ha_from_file(archive.path(), &destination)
        })
        .await
        .map_err(|e| invalid(e.to_string()))??;
        let embedded: SnapshotNote = serde_json::from_slice(&std::fs::read(
            staging.path().join(tenant).join(SNAPSHOT_FILE),
        )?)?;
        if embedded.format != 1
            || embedded.tenant_id != tenant
            || embedded.index_identity != identity
            || embedded.cursor != note.cursor
            || embedded.floor != note.floor
            || embedded.leadership() != note.leadership()
            || flapjack::index::oplog::read_committed_seq(&staging.path().join(tenant))
                < note.cursor.source_seq
        {
            return Err(invalid("snapshot state and log position disagree"));
        }
        leadership = note.leadership();
        cursor = note.cursor;
        snapshot_install_ms = install_started.elapsed().as_secs_f64() * 1000.0;
    } else {
        snapshot_download_ms = download_started.elapsed().as_secs_f64() * 1000.0;
        let install_started = std::time::Instant::now();
        staged.create_tenant(tenant)?;
        snapshot_install_ms = install_started.elapsed().as_secs_f64() * 1000.0;
    }
    // Validate snapshot settings even if there is no remaining log suffix.
    config.prepare_replay_queue(&staged, tenant)?;
    let replay_started = std::time::Instant::now();
    let mut replayed_objects = 0;
    let mut replayed_entries = 0;
    loop {
        if let Some((log, context, _)) = &generation {
            context.check_current(log)?;
        }
        // Status/socket retries belong to the native transport. Restore may
        // renew only a stalled read, keeping its unapplied cursor unchanged.
        let bytes = match restore_read(tenant, || config.next_log_object(tenant, identity, &cursor))
            .await?
        {
            NextLogObject::Object(bytes) => bytes,
            NextLogObject::End => break,
            _ => {
                return Err(invalid(
                    "restore must restart from a newer verified image or repair a log hole",
                ))
            }
        };
        let group = restore_read(tenant, || {
            config.read_replay_group(tenant, identity, &cursor, &leadership, &bytes)
        })
        .await?;
        let complete = if group.reached_missing_slot {
            match restore_read(tenant, || {
                config.next_log_object(tenant, identity, &group.cursor)
            })
            .await?
            {
                NextLogObject::End => true,
                NextLogObject::Object(_) => false,
                _ => return Err(invalid("restore reached a hole or a newer snapshot floor")),
            }
        } else {
            false
        };
        let before = flapjack::index::oplog::read_committed_seq(&staging.path().join(tenant));
        // Even an entirely covered group raises the client task-number floor.
        // The applier itself skips rows already present in the archive.
        staged.replay_ha_entries(tenant, &group.entries).await?;
        let seq = staged
            .get_existing_oplog(tenant)?
            .map(|oplog| oplog.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        if seq != before.max(group.cursor.source_seq) {
            return Err(invalid("replay changed source sequence coordinates"));
        }
        replayed_objects += group.objects;
        replayed_entries += group.entries.len();
        cursor = group.cursor;
        leadership = group.leadership;
        // New arrivals during this final commit are tailed after publication.
        // Waiting for another post-commit End can starve a fresh busy follower.
        if complete {
            break;
        }
    }
    if flapjack::index::oplog::read_committed_seq(&staging.path().join(tenant)) != cursor.source_seq
    {
        return Err(invalid("snapshot contents exceed the confirmed log tail"));
    }
    let log_replay_ms = replay_started.elapsed().as_secs_f64() * 1000.0;
    let publish_started = std::time::Instant::now();
    staged.drain_all_write_queues().await?;
    save_recovered_position(
        &staging.path().join(tenant),
        identity,
        &config.prefix,
        cursor.clone(),
        leadership,
    )?;
    let task_floor = staged.ha_task_number_floor();
    flapjack::index::ha_log::save_recovered_task_floor(&staging.path().join(tenant), task_floor)?;
    manager.raise_ha_task_floor(task_floor)?;
    // Release all Tantivy and sqlite handles before the directory is moved.
    staged.unload(&tenant.to_string())?;
    drop(staged);
    let synced_tree = staging.path().join(tenant);
    let owner = Arc::clone(&staging);
    let pin = generation.as_ref().map(|(_, _, pin)| pin.clone());
    tokio::task::spawn_blocking(move || {
        let _owner = owner;
        let _pin = pin;
        flapjack::index::snapshot::sync_ha_tree(&synced_tree)
    })
    .await
    .map_err(|e| invalid(e.to_string()))??;
    if let Some((log, context, _)) = &generation {
        context.check_current(log)?;
    }
    std::fs::rename(staging.path().join(tenant), manager.base_path.join(tenant))?;
    std::fs::File::open(&manager.base_path)?.sync_all()?;
    flapjack::index::ha_log::finish_rebuild(&manager.base_path, tenant)?;
    tracing::info!(
        tenant,
        slot = cursor.slot,
        seq = cursor.source_seq,
        restore_elapsed_ms = restore_started.elapsed().as_secs_f64() * 1000.0,
        snapshot_download_ms,
        snapshot_install_ms,
        log_replay_ms,
        publish_ms = publish_started.elapsed().as_secs_f64() * 1000.0,
        snapshot_bytes,
        replayed_objects,
        replayed_entries,
        "HA snapshot plus log restore complete"
    );
    Ok(())
}

// This is the restore owner's existing same-cursor recovery, separate from
// transport attempts. A status failure never renews its exhausted IO budget.
async fn restore_read<T, F, Fut>(tenant: &str, mut read: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    for attempt in 1..=3 {
        match read().await {
            Err(
                error @ FlapjackError::HaSnapshotReadUnavailable {
                    cause:
                        flapjack::error::SnapshotReadFailure::Deadline
                        | flapjack::error::SnapshotReadFailure::MissingNote,
                    ..
                },
            ) if attempt < 3 => {
                tracing::warn!(tenant,attempt,retrying=true,delay_ms=100u64,%error,"retrying HA restore read at unchanged cursor");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => return result,
        }
    }
    unreachable!("the third restore read returns its result")
}

/// Capture immutable committed input under a bounded hold, then confirm, archive and upload.
pub(crate) async fn snapshot_to_s3(
    manager: &Arc<IndexManager>,
    tenant: &str,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let context = log.index_context(tenant).ok_or_else(|| {
        FlapjackError::Forbidden("HA snapshots are not configured for this index".into())
    })?;
    snapshot_context_to_s3(manager, &context).await
}

/// Keep the admitted generation and namespace through export and upload. A
/// scheduled export must never re-resolve its name into a replacement index.
pub(crate) async fn snapshot_context_to_s3(
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let lifetime = log.snapshot_lifetime(context).await?;
    let manager = Arc::clone(manager);
    let context = context.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _lifetime = lifetime;
        let span = tracing::debug_span!(target: "flapjack_snapshot_timing", "snapshot",
            timing_id = %uuid::Uuid::new_v4());
        let result = snapshot_owned_to_s3(&manager, &context)
            .instrument(span)
            .await;
        let _ = send.send(result);
    });
    receive.await.map_err(|error| invalid(error.to_string()))?
}

fn snapshot_disk_shape(path: &std::path::Path) -> serde_json::Value {
    fn bytes(path: &std::path::Path) -> Option<u64> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Some(meta.len()),
            Ok(meta) if meta.is_dir() => {
                std::fs::read_dir(path).ok()?.try_fold(0u64, |sum, entry| {
                    sum.checked_add(bytes(&entry.ok()?.path())?)
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
            _ => None,
        }
    }
    let segments = std::fs::read(path.join("meta.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|meta| {
            meta.get("segments")
                .and_then(|v| v.as_array())
                .map(|v| v.len())
        });
    serde_json::json!({"segments": segments, "oplog_bytes": bytes(&path.join("oplog")),
        "version_store_bytes": bytes(&path.join("version_store"))})
}

async fn observe_snapshot_start(tenant: &str, path: &std::path::Path) -> Option<serde_json::Value> {
    let before = if tracing::enabled!(target: "flapjack_snapshot_timing", tracing::Level::DEBUG) {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || snapshot_disk_shape(&path))
            .await
            .ok()
    } else {
        None
    };
    tracing::debug!(target: "flapjack_snapshot_timing", tenant, phase = "snapshot_start",
        before = %before.as_ref().unwrap_or(&serde_json::Value::Null));
    before
}

async fn snapshot_owned_to_s3(
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let mut metrics = flapjack::index::ha_log::SnapshotMetrics::default();
    let result = snapshot_attempt_to_s3(manager, context, &mut metrics).await;
    log.finish_snapshot_attempt(context, &metrics, &result);
    result
}

async fn snapshot_attempt_to_s3(
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
    metrics: &mut flapjack::index::ha_log::SnapshotMetrics,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let registration = context.registration();
    let tenant = registration.tenant_id.as_str();
    let config = context.config();
    let _before = observe_snapshot_start(tenant, &manager.base_path.join(tenant)).await;
    let flapjack::index::ha_log::SnapshotCapture {
        mut note,
        contents_seq,
        stage,
        writer,
        guard: _capture_guard,
    } = log
        .capture_snapshot_context(manager, context, metrics)
        .await?;
    let write_quiesce_ms = metrics.hold_ms;
    #[cfg(any(test, feature = "fault-injection"))]
    tokio::task::spawn_blocking(|| {
        flapjack::index::snapshot::ha_snapshot_checkpoint_for_test("STAGE")
    })
    .await
    .map_err(|error| invalid(error.to_string()))??;
    metrics.step = "upload confirmation";
    if writer {
        log.wait_snapshot_publish(context, contents_seq).await?;
    }
    metrics.step = "archive";
    let archive_started = std::time::Instant::now();
    let archive = tokio::task::spawn_blocking(move || stage.archive())
        .await
        .map_err(|error| invalid(error.to_string()))??;
    let snapshot_export_ms = write_quiesce_ms + archive_started.elapsed().as_secs_f64() * 1000.0;
    metrics.step = "upload";
    let timestamp = chrono::Utc::now()
        .timestamp_nanos_opt()
        .ok_or_else(|| invalid("snapshot clock out of range"))?;
    let key = format!(
        "snapshots/{}/{:020}-{timestamp}-{}.tar.gz",
        note.index_identity,
        note.cursor.slot,
        uuid::Uuid::new_v4()
    );
    note.snapshot_key = key.clone();
    let size = archive.as_file().metadata()?.len();
    let (archive, digest) = tokio::task::spawn_blocking(move || {
        let digest = sha256_file(archive.path())?;
        Ok::<_, FlapjackError>((archive, digest))
    })
    .await
    .map_err(|e| invalid(e.to_string()))??;
    note.snapshot_sha256 = digest;
    let upload_started = std::time::Instant::now();
    context.check_not_retired()?;
    let barrier = flapjack::index::ha_log::begin_snapshot_upload(manager, context, &key)?;
    config.create_file(&key, archive.path()).await?;
    flapjack::index::ha_log::finish_snapshot_upload(manager, &barrier)?;
    #[cfg(any(test, feature = "fault-injection"))]
    tokio::task::spawn_blocking(|| {
        flapjack::index::snapshot::ha_snapshot_checkpoint_for_test("UPLOAD")
    })
    .await
    .map_err(|error| invalid(error.to_string()))??;

    let snapshot_upload_ms = upload_started.elapsed().as_secs_f64() * 1000.0;
    context.check_not_retired()?;
    let barrier =
        flapjack::index::ha_log::begin_snapshot_upload(manager, context, &format!("{key}.json"))?;
    config
        .create(&format!("{key}.json"), &serde_json::to_vec(&note)?)
        .await?;
    flapjack::index::ha_log::finish_snapshot_upload(manager, &barrier)?;
    let published_key = format!("{key}.json");
    let published = config
        .get(&published_key)
        .await?
        .ok_or_else(|| invalid("published snapshot note read-back missing"))?;
    if published != serde_json::to_vec(&note)? {
        return Err(invalid("published snapshot note read-back differs"));
    }
    log.snapshot_published_context(manager, context, note.clone())
        .await?;
    config
        .retain_two_snapshots(tenant, &registration.identity)
        .await?;
    Ok(
        serde_json::json!({"status": "uploaded", "key": key, "size_bytes": size, "upload_mode": config.snapshot_upload_mode(size), "log_number": note.cursor.slot, "source_seq": note.cursor.source_seq, "contents_seq": contents_seq, "floor": 0, "write_quiesce_ms": write_quiesce_ms, "snapshot_export_ms": snapshot_export_ms, "snapshot_upload_ms": snapshot_upload_ms}),
    )
}

/// Admit before any index effect; the canonical worker retains the operation if
/// its HTTP waiter expires. Rules and synonyms wait for their exact row in S3.
pub(crate) async fn metadata_write(
    state: &Arc<crate::handlers::AppState>,
    tenant: &str,
    operation: &str,
    payload: serde_json::Value,
) -> std::result::Result<axum::Json<serde_json::Value>, crate::error_response::HandlerError> {
    admit_document_index(&state.manager, tenant)?;
    let task = state
        .manager
        .enqueue_ha_metadata(tenant, operation, payload, None)
        .await?;
    state.manager.wait_for_write_durable(&task.id).await?;
    let timestamp = if operation == "delete_synonym" {
        "deletedAt"
    } else {
        "updatedAt"
    };
    Ok(axum::Json(serde_json::json!({
        "taskID": task.numeric_id,
        (timestamp): chrono::Utc::now().to_rfc3339()
    })))
}

pub(crate) fn fixed_refusal() -> crate::error_response::HandlerError {
    FlapjackError::HaOperationRefused.into()
}

async fn settings_payload_guard(
    request: axum::extract::Request,
) -> std::result::Result<axum::extract::Request, axum::response::Response> {
    use axum::response::IntoResponse;
    let limit = crate::router::max_body_mb_from_value(
        std::env::var("FLAPJACK_MAX_BODY_MB").ok().as_deref(),
    )
    .saturating_mul(1024 * 1024);
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|_| {
        crate::error_response::json_error(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "Request body too large",
        )
    })?;
    if serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            value.as_object().map(|fields| {
                ["primary", "embedders"]
                    .iter()
                    .any(|key| fields.contains_key(*key))
            })
        })
        .unwrap_or(false)
    {
        return Err(fixed_refusal().into_response());
    }
    Ok(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
}

/// A writer barrier for control-plane reads. This route deliberately owns its
/// deadline rather than entering the document request/adoption middleware.
pub(crate) async fn settle(
    axum::extract::State(state): axum::extract::State<Arc<crate::handlers::AppState>>,
    axum::extract::Path(index): axum::extract::Path<String>,
) -> std::result::Result<axum::response::Response, crate::error_response::HandlerError> {
    use axum::response::IntoResponse;
    admit_document_index(&state.manager, &index)?;
    let log = state
        .manager
        .ha_log()
        .ok_or(FlapjackError::WriteNotApplied)?;
    let operation = async {
        state.manager.settle_ha_accepted_tasks(&index).await?;
        let task = state
            .manager
            .admit_ha_document_actions(
                &index,
                vec![flapjack::index::write_queue::WriteAction::HaSettle],
            )
            .await?;
        state.manager.wait_for_write_durable(&task.id).await?;
        Ok::<_, FlapjackError>(task)
    };
    match tokio::time::timeout_at(log.write_deadline(), operation).await {
        Ok(Ok(task)) => {
            Ok(axum::Json(serde_json::json!({"taskID": task.numeric_id})).into_response())
        }
        Ok(Err(error)) => Ok(settle_error_response(error)),
        Err(_) => Ok(settle_error_response(FlapjackError::WriteAckTimeout)),
    }
}

fn settle_error_response(error: FlapjackError) -> axum::response::Response {
    use axum::response::IntoResponse;
    let ambiguous = error.write_outcome_is_unknown();
    let mut response = error.into_response();
    // Settle is a repeatable admin barrier, not a document resend. Keep its
    // existing one-second controller pacing even when the barrier times out.
    if ambiguous {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("1"),
        );
    }
    response
}

#[cfg(test)]
pub(crate) mod snapshot_capture_tests;

#[cfg(all(test, feature = "fault-injection"))]
mod fence_settle_tests;

#[cfg(test)]
mod transport_contract_tests;

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::test_helpers::{EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX};
    use axum::{http::StatusCode, response::IntoResponse};
    use tempfile::TempDir;
    use wiremock::{
        matchers::{method, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    #[serial_test::serial]
    #[allow(clippy::await_holding_lock)]
    async fn superseded_writer_refuses_with_retryable_status_without_opening_tenant() {
        let _env = ENV_MUTEX.lock().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(query_param("list-type", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ListBucketResult><Name>admission</Name><IsTruncated>false</IsTruncated></ListBucketResult>"))
            .with_priority(1).mount(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .with_priority(2)
            .mount(&server)
            .await;
        let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "admission");
        let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
        let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
        let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
        let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
        let _identities =
            EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"move-back"}"#);
        let temp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&temp).build_shared();
        state.manager.create_tenant("docs").unwrap();
        let mut config = HaLogConfig::from_env().unwrap().unwrap();
        config.prepare_registrations(temp.path()).unwrap();
        state.manager.enable_ha_log(config).await.unwrap();
        let log = state.manager.ha_log().unwrap();
        let context = log.index_context("docs").unwrap();
        context.fail("superseded during move-back");
        let loaded_before = state.manager.loaded_tenant_ids();
        let tasks_before = state.manager.tenant_tasks_snapshot_for_test("docs");
        assert!(log.admit("docs").is_err());
        let response = admit_document_index(&state.manager, "docs")
            .unwrap_err()
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").unwrap(), "1");
        assert_eq!(
            response
                .headers()
                .get("x-flapjack-write-ambiguous")
                .unwrap(),
            "false"
        );
        assert_eq!(state.manager.loaded_tenant_ids(), loaded_before);
        assert_eq!(
            state
                .manager
                .tenant_tasks_snapshot_for_test("docs")
                .iter()
                .map(|task| task.id.clone())
                .collect::<Vec<_>>(),
            tasks_before
                .iter()
                .map(|task| task.id.clone())
                .collect::<Vec<_>>()
        );
        let unconfigured = admit_document_index(&state.manager, "unlisted")
            .unwrap_err()
            .into_response();
        assert_eq!(unconfigured.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            unconfigured
                .headers()
                .get("x-flapjack-write-ambiguous")
                .unwrap(),
            "false"
        );
        assert!(!temp.path().join("unlisted").exists());
        state.manager.graceful_shutdown().await;
    }
}
